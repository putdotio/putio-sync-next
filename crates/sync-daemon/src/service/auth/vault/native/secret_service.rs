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

const BUS_WITHOUT_ACTIVATION: &str = r#"<busconfig>
    <type>session</type>
    <listen>unix:runtime=yes</listen>
    <auth>EXTERNAL</auth>
    <policy context="default">
        <allow send_destination="*"/>
        <allow receive_sender="*"/>
        <allow own="*"/>
    </policy>
</busconfig>"#;
const SERVICE: &str = "org.freedesktop.secrets";
const SERVICE_PATH: &str = "/org/freedesktop/secrets";
const INTERFACE: &str = "org.freedesktop.Secret.Service";
const LOGIN: &str = "/org/freedesktop/secrets/collection/login";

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

fn busctl(root: &Path, name: &str, args: &[&str], expected: &str) -> Check {
    let (status, text) = run(
        root,
        name,
        command(root, "busctl")
            .arg(format!("--address=unix:path={}/bus", root.display()))
            .args(args),
    )?;
    if !status.success() || text.trim() != expected {
        return Err(format!("unexpected {name}: {status}, {:?}", text.trim()));
    }
    Ok(())
}

fn verify_owner(root: &Path, pid: u32) -> Check {
    busctl(
        root,
        "Secret Service owner",
        &[
            "call",
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetConnectionUnixProcessID",
            "s",
            SERVICE,
        ],
        &format!("u {pid}"),
    )
}

fn expect_locked(root: &Path, locked: bool) -> Check {
    busctl(
        root,
        "default collection",
        &[
            "call",
            SERVICE,
            SERVICE_PATH,
            INTERFACE,
            "ReadAlias",
            "s",
            "default",
        ],
        &format!("o \"{LOGIN}\""),
    )?;
    busctl(
        root,
        &format!("collection state (expected Locked={locked})"),
        &[
            "get-property",
            SERVICE,
            LOGIN,
            "org.freedesktop.Secret.Collection",
            "Locked",
        ],
        &format!("b {locked}"),
    )
}

fn locked_restore(root: &Path, pid: u32) -> Check {
    phase(root, "save")?;
    verify_owner(root, pid)?;
    expect_locked(root, false)?;
    busctl(
        root,
        "collection lock reply",
        &[
            "call",
            SERVICE,
            SERVICE_PATH,
            INTERFACE,
            "Lock",
            "ao",
            "1",
            LOGIN,
        ],
        &format!("aoo 1 \"{LOGIN}\" \"/\""),
    )?;
    expect_locked(root, true)?;
    let quiet = calls(root, || phase(root, "quiet").map(drop))?;
    if !quiet.contains("Member=SearchItems") {
        return Err("the monitor missed the quiet read".into());
    }
    if ASKS.iter().any(|call| quiet.contains(call)) {
        return Err("a quiet read asked for a password".into());
    }
    let loud = calls(root, || phase(root, "locked").map(drop))?;
    if !loud.contains(ASKS[0]) {
        return Err("the monitor missed the unlock of a read by the user".into());
    }
    expect_locked(root, true)
}

/// Calls that can open a password dialog.
const ASKS: [&str; 2] = ["Member=Unlock", "Member=Prompt"];

/// The messages of the Secret Service while `body` runs.
fn calls(root: &Path, body: impl FnOnce() -> Check) -> Check<String> {
    const LAST: &str = "LastCall";
    let path = root.join("calls");
    let log = std::fs::File::create(&path).map_err(|_| "create call log")?;
    let mut child = command(root, "busctl")
        .arg(format!("--address=unix:path={}/bus", root.display()))
        .args(["monitor", SERVICE])
        .stdout(log.try_clone().map_err(|_| "capture calls")?)
        .stderr(log)
        .spawn()
        .map_err(|_| "start the bus monitor")?;
    let shown = |text: &str| -> Check<String> {
        for _ in 0..400 {
            let log = std::fs::read(&path).map_err(|_| "read call log")?;
            let log = String::from_utf8_lossy(&log).into_owned();
            if log.contains(text) {
                return Ok(log);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err(format!("the bus monitor never showed {text:?}"))
    };
    let result = shown("Monitoring bus message stream")
        .and_then(|_| body())
        .and_then(|()| {
            // The service refuses this call. It only marks the end of the log.
            run(
                root,
                "end of the call log",
                command(root, "busctl")
                    .arg(format!("--address=unix:path={}/bus", root.display()))
                    .args(["call", SERVICE, SERVICE_PATH, INTERFACE, LAST]),
            )?;
            shown(&format!("Member={LAST}"))
        });
    finish(result, stop(&mut child))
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
            command(root, "gdbus").args(["wait", "--session", "--timeout", "8", SERVICE]),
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
    let config = root.join("bus.conf");
    std::fs::write(&config, BUS_WITHOUT_ACTIVATION).map_err(|_| "write private bus config")?;
    let mut cmd = command(root, "dbus-daemon");
    cmd.arg("--config-file")
        .arg(config)
        .args(["--nofork", "--print-address=1"])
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
        let original = keyring(root, |pid| locked_restore(root, pid))?;
        keyring(root, |pid| {
            if original == pid {
                return Err("Secret Service owner did not change".into());
            }
            expect_locked(root, false)?;
            reload_and_logout(root)
        })?;
        Ok(
            "GNOME Keyring: collection locked before and after restore (Locked) without UI or \
            validation requests; restored both after restart and unlock on the same private bus \
            and storage; verified new Secret Service owner; both processes stopped"
                .into(),
        )
    })
}
