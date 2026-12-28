#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Registers Sync with the real launchd or systemd of this user, so it runs only on a disposable
//! machine or in CI: set `SYNC_LAB_LOGIN` to the command that logs the user in again.
//! On macOS, `launchd` means that the test unloads and loads the agent as a login does.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::REFUSED;
use sync_lab::installed::{IDLE, Installed, LABEL, OFF, answer, done, end, off, wait};
use sync_lab::{Library, host};

const WHILE_LOGGED_IN: &str = "Sync ends when you log out, even during a download. To keep it on after a logout, run: loginctl enable-linger";

fn plan(always: bool) -> &'static str {
    if always {
        "Sync will start when this computer starts. After a restart, downloads may wait until you log in with your password."
    } else {
        "Sync will start when you log in and end when you log out, even during a download. To keep it on after a logout, run: loginctl enable-linger"
    }
}

struct Login {
    sync: Installed,
    again: String,
}

/// Whether the system knows a service with the name of the lab.
fn known() -> io::Result<bool> {
    let output = if cfg!(target_os = "macos") {
        Process::new("/bin/launchctl")
            .args(["print", &target()])
            .output()?
    } else {
        let unit = format!("{LABEL}.service");
        Process::new("systemctl")
            .args(["--user", "cat", &unit])
            .output()?
    };
    Ok(output.status.success())
}

/// Whether systemd keeps the services of this user after the last logout.
fn lingers() -> io::Result<bool> {
    let name = Process::new("id").arg("-un").output()?.stdout;
    let name = String::from_utf8_lossy(&name).into_owned();
    Ok(Path::new("/var/lib/systemd/linger")
        .join(name.trim_end())
        .exists())
}

impl Login {
    /// The exports that the login service cannot pass on.
    fn lab_exports(&self) -> String {
        let mut exports = String::new();
        for (name, value) in self.sync.command("sync-daemon").get_envs() {
            let value = value.unwrap_or_default().to_string_lossy();
            let name = name.to_string_lossy();
            if name.starts_with("SYNC_LAB") {
                exports.push_str(&format!("export {name}='{value}'\n"));
            }
        }
        exports
    }

    /// The login service passes no lab settings on, so a script next to the client adds them.
    fn wrap(&self) -> io::Result<()> {
        let daemon = self.sync.root.join("sync-daemon");
        let real = self.sync.root.join("sync-daemon-real");
        fs::rename(&daemon, &real)?;
        let mut script = "#!/bin/sh\n".to_owned();
        script.push_str(&self.lab_exports());
        let real = real.display();
        script.push_str(&format!("exec '{real}' \"$@\"\n"));
        fs::write(&daemon, script)?;
        fs::set_permissions(&daemon, fs::Permissions::from_mode(0o755))
    }

    fn cli(&self, args: &[&str]) -> io::Result<sync_lab::installed::Answer> {
        answer(self.spawn(args)?)
    }

    fn spawn(&self, args: &[&str]) -> io::Result<Child> {
        self.command(args).spawn()
    }

    fn command(&self, args: &[&str]) -> Process {
        let mut command = self.sync.command("putio-sync");
        if cfg!(target_os = "linux") {
            // systemd reads the units of the real home. The profile stays in the lab.
            command.env("XDG_STATE_HOME", self.sync.home.path().join(".local/state"));
            for name in [
                "HOME",
                "PATH",
                "XDG_RUNTIME_DIR",
                "DBUS_SESSION_BUS_ADDRESS",
            ] {
                if let Some(value) = std::env::var_os(name) {
                    command.env(name, value);
                }
            }
        }
        command.env("SYNC_LAB_PATIENCE", "10");
        command.args(args);
        command
    }

    fn state(&self) -> io::Result<String> {
        let text = self.cli(&["autostart"])?.out;
        Ok(match &*text {
            text if text.starts_with("The start at login is on.") => "Installed",
            text if text.contains("is on, but its settings are outdated") => "Outdated",
            text if text.contains("does not work, because systemd") => "Refused",
            _ if cfg!(target_os = "linux") && known()? => "Disabled",
            _ => "Missing",
        }
        .into())
    }

    /// What the system runs under the name of the service.
    fn supervised(&self) -> io::Result<bool> {
        let output = if cfg!(target_os = "macos") {
            Process::new("/bin/launchctl")
                .args(["print", &target()])
                .output()?
        } else {
            let unit = format!("{LABEL}.service");
            Process::new("systemctl")
                .args(["--user", "show", "-p", "SubState", &unit])
                .output()?
        };
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        Ok(text.contains("state = running") || text.contains("SubState=running"))
    }

    fn login(&self) -> io::Result<()> {
        if self.again == "launchd" {
            let file = self
                .sync
                .home
                .path()
                .join(format!("Library/LaunchAgents/{LABEL}.plist"));
            let domain = target().replace(&format!("/{LABEL}"), "");
            let _ = Process::new("/bin/launchctl")
                .args(["bootout", &target()])
                .output()?;
            if file.exists() {
                return wait("launchd refuses the agent", || {
                    let mut load = Process::new("/bin/launchctl");
                    let load = load.args(["bootstrap", &domain]).arg(&file).output()?;
                    Ok(load.status.success())
                });
            }
            return Ok(());
        }
        let status = Process::new("sh").args(["-c", &self.again]).status()?;
        assert!(status.success(), "the login command failed");
        wait("no systemd after the login", || {
            let ready = Process::new("systemctl")
                .args(["--user", "show-environment"])
                .output()?;
            Ok(ready.status.success())
        })
    }

    fn running(&self, what: &str) -> io::Result<i32> {
        wait(what, || {
            Ok(self.supervised()? && self.cli(&["status"])?.code == Some(0))
        })?;
        let services = self.sync.services()?;
        assert_eq!(services.len(), 1, "{what}");
        Ok(services[0])
    }

    fn ok(&self, args: &[&str]) -> io::Result<()> {
        let answer = self.cli(args)?;
        assert_eq!(
            (answer.code, &*answer.err),
            (Some(0), ""),
            "{args:?}: {answer:?}"
        );
        Ok(())
    }

    /// Watch longer than launchd (10 s) or systemd (5 s) waits before it starts a program again.
    fn stays_off(&self, login: bool) -> io::Result<()> {
        // A login starts the program once, which reads the saved stop and ends.
        let looks = || -> io::Result<usize> {
            let log = fs::read_to_string(self.sync.profile().join("sync.log"))?;
            Ok(log.matches("Sync is stopped by the user.").count())
        };
        let before = looks()?;
        if login {
            self.login()?;
        }
        let end = Instant::now() + Duration::from_secs(12);
        while Instant::now() < end {
            if !self.sync.services()?.is_empty() {
                thread::sleep(Duration::from_secs(1));
                let left = self.sync.services()?;
                assert!(left.is_empty(), "a stopped service came back");
            }
            thread::sleep(Duration::from_millis(200));
        }
        let starts = looks()? - before;
        if login {
            assert_eq!(starts, 1, "the login service must read the saved Stop once");
        } else {
            assert!(starts <= 1, "a stopped service started {starts} times");
        }
        assert_eq!(self.cli(&["status"])?, off(OFF));
        Ok(())
    }
}

impl Login {
    /// Let the login service run another version, and install this one in another folder.
    fn earlier_version(&mut self, word: &str, version: &str) -> io::Result<String> {
        let service = self.running("no service before an update")?;
        let root = self.sync.root.clone();
        let client = root.join("putio-sync").display().to_string();
        let real = root.join("sync-daemon-real");
        let script = format!(
            "#!/bin/sh\n{}[ \"$2\" = --background ] && exec '{client}' other-version \"$1\" {version}\nexec '{}' \"$@\"\n",
            self.lab_exports(),
            real.display()
        );
        let daemon = root.join("sync-daemon");
        let original = fs::read(&daemon)?;
        fs::write(&daemon, script)?;
        end(&[service]);
        wait("no earlier version", || {
            Ok(self.cli(&["status"])?.err.contains("Another version"))
        })?;
        assert!(self.supervised()? && alive(&client)?);
        // The running peer speaks the old protocol. A later login must read the saved Stop.
        if word == "stop" {
            fs::write(daemon, original)?;
        }
        self.sync.root = root.with_file_name(format!("updated-{word}"));
        fs::create_dir(&self.sync.root)?;
        for (from, to) in [
            ("putio-sync", "putio-sync"),
            ("sync-daemon-real", "sync-daemon"),
        ] {
            fs::copy(root.join(from), self.sync.root.join(to))?;
        }
        self.wrap()?;
        Ok(client)
    }
}

#[cfg(target_os = "macos")]
impl Login {
    /// An older service without a claim is refused by Start and Stop. Quitting it
    /// by hand, as the message names, lets the current service start again.
    fn refuses_unverified_version(&mut self, word: &str) -> io::Result<()> {
        let service = self.running("no service before an old version")?;
        let root = self.sync.root.clone();
        let client = root.join("putio-sync").display().to_string();
        let real = root.join("sync-daemon-real");
        let daemon = root.join("sync-daemon");
        let original = fs::read(&daemon)?;
        let script = format!(
            "#!/bin/sh\n{}[ \"$2\" = --background ] && exec '{client}' other-version \"$1\" 1\nexec '{}' \"$@\"\n",
            self.lab_exports(),
            real.display()
        );
        fs::write(&daemon, script)?;
        end(&[service]);
        wait("no unverified version", || {
            Ok(self.cli(&["status"])?.err.contains("Another version"))
        })?;
        assert!(self.supervised()? && alive(&client)?);
        let profile = self.sync.profile();
        let lock = profile.join("owner.lock");
        let original_lock = fs::read(&lock)?;
        let refused = self.cli(&[word])?;
        assert_eq!(refused.code, Some(1), "{word}: {refused:?}");
        assert!(
            refused.err.contains("Transfers may continue"),
            "{word}: {refused:?}"
        );
        assert!(
            refused.err.contains("Activity Monitor"),
            "{word}: {refused:?}"
        );
        assert!(
            alive(&client)?,
            "{word}: the unverified service was signaled"
        );
        assert_eq!(
            fs::read(&lock)?,
            original_lock,
            "{word}: the unverified owner marker changed"
        );
        fs::write(&daemon, &original)?;
        let old = process_ids(&format!("{client} other-version"))?;
        end(&old);
        let recovered = self.running("no service after manual recovery")?;
        wait("the old service still runs", || Ok(!alive(&client)?))?;
        assert_eq!(self.state()?, "Installed");
        assert_eq!(self.running("no service after manual recovery")?, recovered);
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn process_ids(needle: &str) -> io::Result<Vec<i32>> {
    let list = Process::new("ps").args(["-axwwo", "pid=,args="]).output()?;
    assert!(list.status.success());
    let list = String::from_utf8_lossy(&list.stdout).into_owned();
    Ok(list
        .lines()
        .filter(|line| line.contains(needle))
        .filter_map(|line| line.split_whitespace().next()?.parse().ok())
        .collect())
}

impl Login {
    fn only_systemd(&mut self) -> io::Result<()> {
        let unit = format!("{LABEL}.service");
        let systemctl = |args: &[&str]| -> io::Result<String> {
            let mut command = Process::new("systemctl");
            let output = command.arg("--user").args(args).arg(&unit).output()?;
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        };
        systemctl(&["disable"])?;
        assert_eq!(self.state()?, "Disabled");
        systemctl(&["enable"])?;
        assert_eq!(self.state()?, "Installed");

        let program = self.sync.root.join("sync-daemon");
        let away = self.sync.root.join("deleted");
        let service = self.running("no service before a deletion")?;
        fs::rename(&program, &away)?;
        end(&[service]);
        wait("systemd tries a deleted program without end", || {
            Ok(systemctl(&["show", "-p", "ActiveState"])? == "ActiveState=failed\n")
        })?;
        let tries = || systemctl(&["show", "-p", "NRestarts"]);
        let before = tries()?;
        thread::sleep(Duration::from_secs(12));
        assert_eq!(tries()?, before);
        fs::rename(&away, &program)?;
        self.ok(&["start"])?;
        let service = self.running("no service after a new installation")?;
        fs::rename(&program, &away)?;
        end(&[service]);
        wait("systemd tries a deleted program again", || {
            Ok(systemctl(&["show", "-p", "ActiveState"])? == "ActiveState=failed\n")
        })?;
        fs::rename(&away, &program)?;
        self.login()?;
        self.running("no service at the login after a new installation")?;

        let plain = self.sync.root.clone();
        let quoted = plain.with_file_name("the \"new\" one");
        for (from, to) in [(&plain, &quoted), (&quoted, &plain)] {
            self.ok(&["stop"])?;
            fs::rename(from, to)?;
            self.sync.root = to.clone();
            let script = to.join("sync-daemon");
            fs::rename(to.join("sync-daemon-real"), &script)?;
            self.wrap()?;
            self.ok(&["start"])?;
            if to == &quoted {
                let install = self.cli(&["autostart", "on"])?;
                assert_eq!(install.code, Some(1), "{install:?}");
                let cause = "does not accept a quote or a backslash";
                assert!(install.err.contains(cause), "{install:?}");
                assert!(!self.supervised()?);
                assert_eq!(self.state()?, "Refused");
            }
        }
        self.running("no service in a folder with a plain name")?;
        Ok(())
    }
}

impl Login {
    /// The first `add` hands its running download to systemd, also when the user presses Ctrl-C
    /// at the moment when systemd gets the service.
    fn first_add(&self, always: bool, interrupted: bool) -> io::Result<()> {
        let cloud = &self.sync.lab.cloud;
        let (film, here) = cloud.library(|library| {
            let movies = library.folder(0, format!("Movies {interrupted}"));
            let film = library.file(movies, "film.mkv", 3_000_000);
            (film, library.file(movies, "here.mkv", 2_000_000))
        });
        let name = format!("Movies {interrupted}");
        let local = self.sync.home.path().join(&name);
        fs::create_dir(&local)?;
        let bytes = cloud.library(|library| library.bytes(here))?;
        fs::write(local.join("here.mkv"), bytes)?;
        self.ok(&["stop"])?;
        self.ok(&["autostart", "off"])?;
        // As if the user never chose, so that `add` offers it.
        fs::remove_file(self.sync.profile().join("login.off"))?;
        self.ok(&["start"])?;
        if !interrupted {
            self.sync.sign_in()?;
        }
        cloud.set_link(sync_lab::Link {
            delay: Duration::ZERO,
            pace: Duration::from_millis(20),
        });
        cloud.take_requests();
        let path = local.display().to_string();
        let remote = format!("/{name}");
        let mut add = self.command(&["add", &remote, &path, "--yes"]);
        if interrupted {
            let tools = self.sync.root.join("tools");
            fs::create_dir(&tools)?;
            let tool = tools.join("systemctl");
            let earlier = std::env::var("PATH").map_err(io::Error::other)?;
            fs::write(
                &tool,
                format!(
                    "#!/bin/sh\nPATH='{earlier}'\n[ \"$2\" = enable ] && kill -s INT -- -$PPID\nexec systemctl \"$@\"\n"
                ),
            )?;
            fs::set_permissions(tool, fs::Permissions::from_mode(0o755))?;
            add.env("PATH", format!("{}:{earlier}", tools.display()));
            add.process_group(0);
        }
        let added = answer(add.spawn()?)?;
        let code = (!interrupted).then_some(0);
        assert_eq!((added.code, &*added.err), (code, ""), "{added:?}");
        let end = if always {
            "Downloading. You can close this terminal.\nSync starts when this computer starts. After a restart, downloads may wait until you log in with your password.\n"
                .into()
        } else {
            format!("Downloading.\n{WHILE_LOGGED_IN}\n")
        };
        let plan = plan(always);
        let end = format!("{plan}\n{end}");
        assert!(added.out.ends_with(&end), "{added:?}");
        assert_eq!(self.state()?, "Installed");
        let service = self.running("add does not hand the daemon over")?;
        wait("the download does not go on", || {
            Ok(local.join("film.mkv").exists())
        })?;
        let bytes = cloud.library(|library| library.bytes(film))?;
        assert!(fs::read(local.join("film.mkv"))? == bytes);
        assert_eq!(self.running("the service changed")?, service);
        let requests = cloud.take_requests();
        let again = format!("/download/{here}");
        assert!(
            !requests.iter().any(|line| line.contains(&again)),
            "{requests:?}"
        );
        self.login()?;
        let service = self.running("no service at the login after add")?;
        let hint = "To turn it on, run: putio-sync autostart on";
        let hinted = || Ok(self.cli(&["status"])?.out.contains(hint));
        assert!(!hinted()?);
        let unit = format!("{LABEL}.service");
        let mut disable = Process::new("systemctl");
        assert!(
            disable
                .args(["--user", "disable", &unit])
                .output()?
                .status
                .success()
        );
        wait("status does not name autostart on", hinted)?;
        self.ok(&["autostart", "on"])?;
        assert_eq!(self.running("on changed the service")?, service);
        assert!(!hinted()?);
        // Without its variables systemctl does not see the service that it runs.
        let mut blind = self.command(&["start"]);
        blind
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("DBUS_SESSION_BUS_ADDRESS");
        let blind = answer(blind.spawn()?)?;
        assert_eq!(blind.code, Some(0), "{blind:?}");
        assert_eq!(blind.out.contains("You can close"), always, "{blind:?}");
        self.ok(&["remove", &name.replace(' ', "-"), "--yes"])?;
        Ok(())
    }
}

/// The keyrings of this test. They have a known password, so none of a user can be there.
struct Keyrings(PathBuf);

impl Keyrings {
    fn new() -> io::Result<Self> {
        let data = std::env::var_os("XDG_DATA_HOME").filter(|path| !path.is_empty());
        let data = data.map(PathBuf::from).or_else(|| {
            let home = std::env::var_os("HOME")?;
            Some(Path::new(&home).join(".local/share"))
        });
        let folder = data.ok_or(io::ErrorKind::NotFound)?.join("keyrings");
        let used = fs::read_dir(&folder).is_ok_and(|mut files| files.next().is_some());
        assert!(!used, "{} has keyrings of a user.", folder.display());
        Ok(Self(folder))
    }
}

impl Drop for Keyrings {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Unlock the keyring as the login of a desktop does.
struct Keyring(Child);

impl Keyring {
    fn unlock() -> io::Result<Self> {
        let mut child = Process::new("gnome-keyring-daemon")
            .args(["--foreground", "--replace", "--unlock"])
            .args(["--components", "secrets"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let mut password = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
        password.write_all(b"sync-lab")?;
        drop(password);
        let owner = format!("u {}", child.id());
        let keyring = Self(child);
        // Any other question makes D-Bus start a closed keyring before this one has the name.
        wait("the open keyring does not answer", || {
            let bus = "org.freedesktop.DBus";
            let mut ask = Process::new("busctl");
            ask.args(["--user", "call", bus, "/org/freedesktop/DBus", bus]);
            ask.args(["GetConnectionUnixProcessID", "s", "org.freedesktop.secrets"]);
            let answer = String::from_utf8_lossy(&ask.output()?.stdout).into_owned();
            Ok(answer.trim() == owner)
        })?;
        Ok(keyring)
    }
}

impl Drop for Keyring {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Login {
    /// After a login the keyring can stay locked. Sync waits for it and keeps the saved sign-in.
    fn keyring(&self) -> io::Result<()> {
        self.ok(&["stop"])?;
        let script = self.sync.root.join("sync-daemon");
        let text = fs::read_to_string(&script)?;
        let store = format!("\nexport {}=", host::SECRETS);
        let system = format!("{store}{} #", host::SYSTEM);
        fs::write(&script, text.replace(&store, &system))?;
        let says = |text: &str| wait(text, || Ok(self.cli(&["status"])?.out.contains(text)));

        let text = fs::read_to_string(&script)?;
        let start = |bus: &str| {
            fs::write(&script, text.replace(&store, &format!("\n{bus}{store}")))?;
            self.ok(&["start"])
        };
        let profile = self.sync.profile();
        let fails = |cause: &str| -> io::Result<()> {
            self.sync.lab.cloud.take_requests();
            let error = sync_client::call(&profile, sync_client::Command::Login);
            let error = error.expect_err("a code without a keyring").to_string();
            assert!(error.starts_with(cause), "{error}");
            assert_eq!(self.sync.lab.cloud.take_requests(), [""; 0]);
            Ok(())
        };
        start("export DBUS_SESSION_BUS_ADDRESS=unix:path=/nowhere")?;
        let unreachable = "Sync cannot reach your keyring. Check that your session bus is running. If you have no keyring, install gnome-keyring. Then log in to this computer again with your password. On a server, this also needs pam_gnome_keyring in /etc/pam.d.";
        fails(unreachable)?;
        says(unreachable)?;
        let leaves = |cause: &str| -> io::Result<()> {
            let left = self.cli(&["logout"])?;
            assert_eq!((left.code, &*left.out), (Some(1), ""), "{left:?}");
            assert!(left.err.contains(cause), "{left:?}");
            Ok(())
        };
        leaves(
            "Sync cannot reach your keyring. Check that your session bus is running. When the keyring is available, run \"putio-sync logout\" again.",
        )?;
        self.ok(&["stop"])?;

        start("")?;
        let begun = Instant::now();
        fails("Your keyring is closed.")?;
        leaves("Sync cannot look for a saved sign-in, because your keyring is closed.")?;
        assert!(begun.elapsed() < Duration::from_secs(20), "no quick answer");
        let open = Keyring::unlock()?;
        self.ok(&["logout"])?;
        says("Not signed in. Run \"putio-sync login\".")?;
        self.sync.sign_in()?;
        self.login()?;
        drop(open);
        let service = self.running("no service with a locked keyring")?;
        says(
            "Your keyring is closed. To open it, log in to this computer with your password. On a server, this also needs pam_gnome_keyring in /etc/pam.d. If it stays closed, restart this computer. Sync tries again by itself.",
        )?;
        let begun = Instant::now();
        fails("Your keyring is closed.")?;
        assert!(begun.elapsed() < Duration::from_secs(20), "no quick answer");
        let open = Keyring::unlock()?;
        says("Signed in")?;
        assert_eq!(self.running("no service after the unlock")?, service);
        drop(open);
        leaves("The saved credential is still in secure storage.")
    }
}

fn alive(program: &str) -> io::Result<bool> {
    let list = Process::new("ps").args(["-axwwo", "args="]).output()?;
    Ok(String::from_utf8_lossy(&list.stdout).contains(program))
}

impl Drop for Login {
    fn drop(&mut self) {
        let _ = self.cli(&["stop"]);
        let _ = self.cli(&["autostart", "off"]);
        let _ = forget();
    }
}

/// Remove what a killed test left. No user has a service with the name of the lab.
fn forget() -> io::Result<()> {
    if cfg!(target_os = "macos") {
        let mut unload = Process::new("/bin/launchctl");
        unload.args(["bootout", &target()]).output()?;
        return Ok(());
    }
    let unit = format!("{LABEL}.service");
    let systemctl = |args: &[&str]| Process::new("systemctl").arg("--user").args(args).output();
    systemctl(&["disable", "--now", &unit])?;
    let config = std::env::var_os("HOME").ok_or(io::ErrorKind::NotFound)?;
    let folder = Path::new(&config).join(".config/systemd/user");
    for file in [
        folder.join("default.target.wants").join(&unit),
        folder.join(&unit),
    ] {
        match fs::remove_file(file) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => (),
        }
    }
    systemctl(&["daemon-reload"])?;
    systemctl(&["reset-failed", &unit])?;
    Ok(())
}

fn target() -> String {
    // SAFETY: geteuid takes nothing and cannot fail.
    format!("gui/{}/{LABEL}", unsafe { libc::geteuid() })
}

#[test]
fn sync_follows_the_login_until_the_user_stops_it() -> io::Result<()> {
    let Ok(again) = std::env::var("SYNC_LAB_LOGIN") else {
        eprintln!("Skipped: SYNC_LAB_LOGIN is not set.");
        return Ok(());
    };
    let _keyrings = cfg!(target_os = "linux").then(Keyrings::new).transpose()?;
    forget()?;
    assert!(!known()?, "{LABEL} is still registered.");
    let cli = env!("CARGO_BIN_EXE_lab-cli");
    let sync = Installed::new(cli, env!("CARGO_BIN_EXE_lab-daemon"), Library::new(1))?;
    let mut login = Login { sync, again };
    login.wrap()?;

    assert_eq!(login.state()?, "Missing");
    login.ok(&["start"])?;
    assert!(!login.supervised()?);
    assert_eq!(login.state()?, "Missing", "start added a service");
    let first = login.sync.services()?;
    let always = cfg!(target_os = "macos") || lingers()?;
    let hint = done(&format!("The start at login is on.\n{}\n", plan(always)));
    assert_eq!(login.cli(&["autostart", "on"])?, hint);
    assert_eq!(login.state()?, "Installed");
    let handed = login.running("install does not hand the daemon over")?;
    assert_ne!(first, [handed]);
    assert_eq!(login.cli(&["autostart", "on"])?, hint);
    assert_eq!(login.running("a second install ends the service")?, handed);

    for delay in [0, 40, 120, 250, 500] {
        login.ok(&["stop"])?;
        wait("remove leaves the agent of a stopped service", || {
            login.ok(&["autostart", "off"])?;
            Ok(!known()?)
        })?;
        login.ok(&["start"])?;
        assert!(!login.supervised()?);
        let mut install = login.spawn(&["autostart", "on"])?;
        thread::sleep(Duration::from_millis(delay));
        install.kill()?;
        install.wait()?;
        let status = login.cli(&["status"])?;
        assert!(status.code == Some(0) || status == off(IDLE), "{status:?}");
        login.ok(&["start"])?;
        login.sync.settles("not one service after a kill", 1)?;
        assert_eq!(login.cli(&["autostart", "on"])?, hint);
        login.running("no service after a killed install")?;
    }

    for _ in 0..3 {
        login.ok(&["stop"])?;
        login.ok(&["start"])?;
        login.running("start does not use the login service")?;
    }
    let before = login.running("no service")?;
    end(&[before]);
    wait("no restart after a crash", || {
        let now = login.sync.services()?;
        Ok(now.len() == 1 && now[0] != before)
    })?;
    login.running("the restarted service does not answer")?;

    let frozen = login.running("no service to freeze")?;
    // SAFETY: kill takes no pointers, and the process belongs to this test.
    unsafe { libc::kill(frozen, libc::SIGSTOP) };
    assert_eq!(login.cli(&["stop"])?, done(sync_lab::installed::STOPPED));
    login.stays_off(false)?;

    let damaged = login.sync.profile().join("sync.db");
    let saved = fs::read(&damaged)?;
    fs::write(&damaged, "damaged")?;
    let start = login.cli(&["start"])?;
    assert!(start.err.contains("is damaged."), "{start:?}");
    let tries = || -> io::Result<usize> {
        let log = fs::read_to_string(login.sync.profile().join("sync.log"))?;
        Ok(log.matches(REFUSED).count())
    };
    let before = tries()?;
    thread::sleep(Duration::from_secs(25));
    assert_eq!(tries()?, before, "the system starts a damaged Sync again");
    let status = login.cli(&["status"])?;
    assert!(status.out.contains("is damaged."), "{status:?}");
    fs::write(&damaged, saved)?;
    login.ok(&["start"])?;
    login.running("no service after the repair")?;

    // A cause that can pass: the disk of the profile has another number for a while.
    login.ok(&["stop"])?;
    login.sync.settles("the service stays", 0)?;
    let journal = || {
        rusqlite::Connection::open(login.sync.profile().join("runtime.sqlite"))
            .map_err(io::Error::other)
    };
    let location: Vec<u8> = journal()?
        .query_row("SELECT location FROM runtime", [], |row| row.get(0))
        .map_err(io::Error::other)?;
    let relocate = |location: &[u8]| {
        journal()?
            .execute("UPDATE runtime SET location=?1", [location])
            .map_err(io::Error::other)
    };
    relocate(&[0])?;
    let start = login.cli(&["start"])?;
    assert!(start.err.contains("does not recognize"), "{start:?}");
    let before = tries()?;
    wait("the system does not try again", || Ok(tries()? > before))?;
    relocate(&location)?;
    login.running("Sync does not come back by itself")?;

    assert_eq!(login.cli(&["stop"])?, done(sync_lab::installed::STOPPED));
    login.sync.settles("the service stays", 0)?;
    login.stays_off(false)?;
    login.stays_off(true)?;
    assert_eq!(login.state()?, "Installed");

    login.ok(&["start"])?;
    login.running("start does not end the stop")?;
    login.login()?;
    login.running("no service after a login")?;

    for stopped in [false, true] {
        if stopped {
            login.ok(&["stop"])?;
        }
        let moved = login
            .sync
            .root
            .with_file_name(format!("moved $HOME %h {stopped}"));
        fs::rename(&login.sync.root, &moved)?;
        login.sync.root = moved;
        let script = login.sync.root.join("sync-daemon");
        fs::rename(login.sync.root.join("sync-daemon-real"), &script)?;
        login.wrap()?;
        assert_eq!(login.state()?, "Outdated");
        login.ok(&["start"])?;
        assert_eq!(login.state()?, "Installed");
        login.login()?;
        login.running("the login starts the earlier program")?;
    }

    for word in ["start", "stop"] {
        #[cfg(target_os = "macos")]
        login.refuses_unverified_version(word)?;
        let version = if cfg!(target_os = "macos") { "24" } else { "1" };
        let earlier = login.earlier_version(word, version)?;
        assert_eq!(login.state()?, "Outdated");
        login.ok(&[word])?;
        if word == "stop" {
            assert_eq!(login.state()?, "Outdated");
            login.stays_off(false)?;
            login.stays_off(true)?;
            assert_eq!(login.state()?, "Outdated");
            login.ok(&["start"])?;
        }
        assert_eq!(login.state()?, "Installed");
        let service = login.running("the earlier version stays")?;
        thread::sleep(Duration::from_secs(12));
        assert_eq!(login.running("the earlier version is back")?, service);
        assert!(!alive(&earlier)?, "the earlier version still runs");
    }

    if cfg!(target_os = "linux") {
        login.only_systemd()?;
    }

    let service = login.running("no service before the removal")?;
    login.ok(&["autostart", "off"])?;
    assert_eq!(login.state()?, "Missing");
    assert_eq!(login.sync.services()?, [service], "remove ended Sync");
    login.login()?;
    wait("a removed service starts", || Ok(!login.supervised()?))?;
    if cfg!(target_os = "linux") {
        for interrupted in [false, true] {
            login.first_add(always, interrupted)?;
        }
        login.keyring()?;
    }
    Ok(())
}
