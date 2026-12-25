#![cfg(target_os = "linux")]
//! The answers of systemd that a test cannot ask of a real one.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use sync_lab::Library;
use sync_lab::installed::{Answer, IDLE, Installed, answer, done, off, wait};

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
