#![cfg(target_os = "linux")]
//! The answers of systemd that a test cannot ask of a real one.

use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use sync_lab::Library;
use sync_lab::installed::{Answer, IDLE, Installed, LABEL, OFF, STOPPED, answer, done, off, wait};

fn installed(seed: u64) -> io::Result<Installed> {
    let cli = env!("CARGO_BIN_EXE_lab-cli");
    Installed::new(cli, env!("CARGO_BIN_EXE_lab-daemon"), Library::new(seed))
}

fn script(path: &Path, text: &str) -> io::Result<()> {
    fs::write(path, format!("#!/bin/sh\n{text}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

/// Run the client with a systemd that answers `cases` in its own way and accepts all the rest.
fn with_systemd(sync: &Installed, cases: &str, args: &[&str]) -> io::Result<Answer> {
    let tools = sync.root.join("tools");
    fs::create_dir_all(&tools)?;
    let cases = format!("case \"$2\" in\n is-active) exit 3;;\n{cases}\nesac");
    script(&tools.join("systemctl"), &cases)?;
    let path = format!("{}:/usr/bin:/bin", tools.display());
    let mut command = sync.command("putio-sync");
    answer(command.env("PATH", path).args(args).spawn()?)
}

#[test]
fn a_refused_service_leaves_nothing_behind() -> io::Result<()> {
    let sync = installed(31)?;
    let refused = with_systemd(&sync, "enable) exit 1;;", &["autostart", "install"])?;
    assert_eq!(refused.code, Some(1));
    assert!(refused.err.contains("did not accept"), "{refused:?}");
    let state = with_systemd(&sync, "", &["autostart", "state"])?;
    assert_eq!(state, done("Missing\n"));
    Ok(())
}

#[test]
fn a_slow_login_service_gets_as_long_as_a_direct_start() -> io::Result<()> {
    let sync = installed(32)?;
    let program = sync.root.join("sync-daemon");
    let start = format!(
        "start) (sleep 12; exec '{}' '{}' --background) > /dev/null 2>&1 &;;",
        program.display(),
        sync.profile().display()
    );
    let install = with_systemd(&sync, "", &["autostart", "install"])?;
    assert_eq!(install.code, Some(0), "{install:?}");
    assert_eq!(sync.cli(&["status"])?, off(IDLE));
    let started = with_systemd(&sync, &start, &["start"])?;
    assert_eq!((started.code, &*started.err), (Some(0), ""), "{started:?}");
    sync.settles("not one service", 1)
}

#[test]
fn a_newer_service_keeps_its_registration() -> io::Result<()> {
    let sync = installed(33)?;
    sync.start()?;
    sync.kill()?;
    let mut newer = sync.command("putio-sync");
    let newer = newer.arg("other-version").arg(sync.profile()).arg("9999");
    let mut newer = newer.spawn()?;
    wait("no newer version", || {
        Ok(sync.cli(&["status"])?.err.contains("Update putio-sync"))
    })?;
    let install = with_systemd(&sync, "", &["autostart", "install"])?;
    assert!(install.err.contains("Update putio-sync"), "{install:?}");
    let state = with_systemd(&sync, "", &["autostart", "state"])?;
    assert_eq!(state, done("Missing\n"));
    assert!(newer.try_wait()?.is_none(), "install ended a newer service");
    Ok(())
}

/// The daemon that the client starts by itself has no login service.
#[test]
fn a_service_that_systemd_does_not_start_is_not_a_success() -> io::Result<()> {
    let mut sync = installed(34)?;
    let quoted = sync.root.with_file_name("the \"new\" one");
    fs::rename(&sync.root, &quoted)?;
    sync.root = quoted;
    let wants = ".config/systemd/user/default.target.wants";
    let wants = sync.home.path().join(wants);
    fs::create_dir_all(&wants)?;
    symlink("../unit", wants.join(format!("{LABEL}.service")))?;
    let broken = "start) exit 1;;\n show) echo LoadState=bad-setting;;";
    let other = "start) exit 1;;\n show) echo LoadState=loaded;;";
    for (cases, cause, state) in [
        (
            broken,
            "does not accept a quote or a backslash",
            "Refused\n",
        ),
        (other, "systemctl --user status", "Installed\n"),
    ] {
        sync.start()?;
        let install = with_systemd(&sync, cases, &["autostart", "install"])?;
        assert_eq!((install.code, &*install.err), (Some(0), ""), "{install:?}");
        assert!(
            install.out.starts_with("Sync runs now, but "),
            "{install:?}"
        );
        assert!(install.out.contains(cause), "{install:?}");
        let seen = with_systemd(&sync, cases, &["autostart", "state"])?;
        assert_eq!(seen, done(state));
        assert_eq!(sync.cli(&["status"])?.code, Some(0));
        sync.kill()?;
    }
    Ok(())
}

/// Then no login service can be registered.
#[test]
fn sync_works_without_a_folder_for_the_start_at_login() -> io::Result<()> {
    let sync = installed(37)?;
    let state = sync.home.path().join(".local/state");
    let cli = |args: &[&str]| {
        let mut command = sync.command("putio-sync");
        command.env_remove("HOME").env("XDG_STATE_HOME", &state);
        answer(command.args(args).spawn()?)
    };
    // The second start finds a running Sync.
    for command in ["start", "start", "status", "stop"] {
        let seen = cli(&[command])?;
        assert_eq!(
            (seen.code, &*seen.err),
            (Some(0), ""),
            "{command}: {seen:?}"
        );
    }
    assert_eq!(cli(&["status"])?, off(OFF));
    let install = cli(&["autostart", "install"])?;
    assert_eq!(install.code, Some(1), "{install:?}");
    assert!(
        install
            .err
            .starts_with("HOME is not set, so Sync cannot start at login."),
        "{install:?}"
    );
    Ok(())
}

/// For example a folder of root, or a full disk.
#[test]
fn a_unit_that_cannot_change_never_blocks_start_or_stop() -> io::Result<()> {
    let sync = installed(35)?;
    let folder = sync.home.path().join(".config/systemd/user");
    fs::create_dir_all(&folder)?;
    let unit = folder.join(format!("{LABEL}.service"));
    sync.start()?;
    fs::write(&unit, "an earlier unit")?;
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o555))?;
    let start = with_systemd(&sync, "", &["start"])?;
    let running = sync.services()?;
    sync.kill()?;
    let mut earlier = sync.command("putio-sync");
    let earlier = earlier.arg("other-version").arg(sync.profile()).arg("1");
    let mut earlier = earlier.spawn()?;
    wait("no earlier version", || {
        Ok(sync.cli(&["status"])?.err.contains("Another version"))
    })?;
    let stop = with_systemd(&sync, "", &["stop"])?;
    let left = earlier.try_wait()?.is_none();
    earlier.kill()?;
    earlier.wait()?;
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;
    assert_eq!(start.code, Some(0), "{start:?}");
    assert_eq!(running.len(), 1);
    assert_eq!((stop.code, &*stop.out), (Some(0), STOPPED), "{stop:?}");
    assert!(!left, "the earlier version still runs");
    for text in [start.err, stop.err] {
        assert_eq!(text.matches("Warning: ").count(), 1, "{text}");
        assert!(text.contains(&*unit.to_string_lossy()), "{text}");
        assert!(text.contains("You have no permission."), "{text}");
    }
    Ok(())
}

#[test]
fn a_unit_that_the_user_turned_off_is_not_called_installed() -> io::Result<()> {
    let sync = installed(36)?;
    let state = || with_systemd(&sync, "", &["autostart", "state"]);
    with_systemd(&sync, "", &["autostart", "install"])?;
    assert_eq!(state()?, done("Disabled\n"));
    let wants = sync
        .home
        .path()
        .join(".config/systemd/user/default.target.wants");
    fs::create_dir(&wants)?;
    symlink("../unit", wants.join(format!("{LABEL}.service")))?;
    assert_eq!(state()?, done("Installed\n"));
    Ok(())
}
