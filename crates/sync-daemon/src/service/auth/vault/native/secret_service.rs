use super::driver::{
    Check, UNLOCK, command, diagnostics, finish, phase, reload_and_logout, run, wait,
};
use nix::libc;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn stop(child: &mut Child) -> Check {
    let pid = i32::try_from(child.id()).map_err(|_| "invalid child PID")?;
    // SAFETY: This is our unreaped foreground child; its PID cannot be reused until wait.
    if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
        return finish(Err("signal owned process".into()), wait(child).map(drop));
    }
    let status = wait(child)?;
    if !status.success() && status.signal() != Some(libc::SIGTERM) {
        return Err(format!("unexpected daemon exit: {status}"));
    }
    Ok(())
}

fn daemon<T>(
    root: &Path,
    cmd: &mut Command,
    bus: bool,
    body: impl FnOnce(&mut Child) -> Check<T>,
) -> Check<T> {
    let log = tempfile::tempfile_in(root).map_err(|_| "create daemon log")?;
    cmd.stderr(log.try_clone().map_err(|_| "capture daemon errors")?);
    if bus {
        cmd.stdout(Stdio::piped());
    } else {
        cmd.stdin(Stdio::piped())
            .stdout(log.try_clone().map_err(|_| "capture keyring log")?);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("start private daemon ({:?})", e.kind()))?;
    let result = body(&mut child);
    let result = finish(result, stop(&mut child));
    finish(result, diagnostics(log).map(drop))
}

fn verify_owner(root: &Path, pid: u32) -> Check {
    let (status, text) = run(
        root,
        "Secret Service owner",
        command(root, "busctl").args([
            &format!("--address=unix:path={}/bus", root.display()),
            "call",
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetConnectionUnixProcessID",
            "s",
            "org.freedesktop.secrets",
        ]),
    )?;
    if !status.success() || text.trim() != format!("u {pid}") {
        return Err("unexpected Secret Service owner".into());
    }
    Ok(())
}

fn keyring(root: &Path, body: impl FnOnce(u32) -> Check) -> Check<u32> {
    std::fs::create_dir_all(root.join("keyring"))
        .map_err(|_| "create keyring control directory")?;
    let mut cmd = command(root, "gnome-keyring-daemon");
    cmd.args([
        "--foreground",
        "--unlock",
        "--components=secrets",
        "--control-directory",
    ])
    .arg(root.join("keyring"));
    daemon(root, &mut cmd, false, |child| {
        child
            .stdin
            .take()
            .ok_or("missing keyring input")?
            .write_all(UNLOCK.as_bytes())
            .map_err(|_| "unlock private keyring")?;
        let (status, _) = run(
            root,
            "wait for Secret Service",
            command(root, "gdbus").args([
                "wait",
                "--session",
                "--timeout",
                "8",
                "org.freedesktop.secrets",
            ]),
        )?;
        if !status.success() {
            return Err("Secret Service did not acquire its bus name".into());
        }
        let pid = child.id();
        verify_owner(root, pid)?;
        body(pid)?;
        verify_owner(root, pid)?;
        Ok(pid)
    })
}

pub(super) fn exercise(root: &Path) -> Check<String> {
    let address = format!("unix:path={}/bus", root.display());
    let mut cmd = command(root, "dbus-daemon");
    cmd.args(["--session", "--nofork", "--print-address=1"])
        .arg(format!("--address={address}"));
    daemon(root, &mut cmd, true, |bus| {
        let output = bus.stdout.take().ok_or("missing bus address output")?;
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let result = BufReader::new(output).read_line(&mut line).map(|_| line);
            let _ = send.send(result);
        });
        let line = receive
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "private bus readiness deadline")?
            .map_err(|_| "read private bus address")?;
        if line.trim().split(',').next() != Some(address.as_str()) {
            return Err("unexpected session bus address".into());
        }
        let original = keyring(root, |_| phase(root, "save").map(drop))?;
        keyring(root, |pid| {
            if original == pid {
                return Err("Secret Service owner did not change".into());
            }
            reload_and_logout(root)
        })?;
        Ok("GNOME Keyring restarted with the same private bus and storage; verified new Secret Service owner; both processes stopped".into())
    })
}
