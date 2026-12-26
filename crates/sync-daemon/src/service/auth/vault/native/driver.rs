use nix::libc;
use std::env;
use std::fs::File;
use std::io::{Read, Seek};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::Duration;

pub(super) const UNLOCK: &str = "dummy-vault-unlock";
pub(super) type Check<T = ()> = Result<T, String>;

pub(super) fn finish<T>(result: Check<T>, cleanup: Check) -> Check<T> {
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => Err(format!("cleanup: {error}")),
        (Err(error), Err(other)) => Err(format!("{error}; cleanup: {other}")),
    }
}

pub(super) fn command(root: &Path, program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .current_dir(root)
        .stdin(Stdio::null())
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("PATH", "/usr/bin:/bin");
    #[cfg(target_os = "linux")]
    cmd.env(
        "DBUS_SESSION_BUS_ADDRESS",
        format!("unix:path={}/bus", root.display()),
    )
    .env("XDG_RUNTIME_DIR", root)
    .env("XDG_DATA_HOME", root.join("data"))
    .env("XDG_CONFIG_HOME", root.join("config"))
    .env("XDG_CACHE_HOME", root.join("cache"))
    .env("GNOME_KEYRING_CONTROL", root.join("keyring"));
    cmd
}

pub(super) fn wait(child: &mut Child) -> Check<ExitStatus> {
    let (send, receive) = mpsc::channel();
    let pid = child.id();
    std::thread::spawn(move || {
        let mut info = std::mem::MaybeUninit::uninit();
        // SAFETY: waitid writes to valid storage. WNOWAIT leaves reaping to the Child owner.
        let ready = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        let _ = send.send(ready);
    });
    let outcome = match receive.recv_timeout(Duration::from_secs(10)) {
        Ok(0) => return child.wait().map_err(|_| "reap child".into()),
        Ok(_) => "wait for child failed",
        Err(_) => "child deadline exceeded",
    };
    let killed = child.kill().map_err(|_| "terminate child".to_owned());
    let reaped = child
        .wait()
        .map(|_| ())
        .map_err(|_| "reap child".to_owned());
    finish(Err(outcome.into()), finish(killed, reaped))
}

fn clean(text: &str) -> Check {
    if ["dummy-vault-", "fixture-private", "fixture-token"]
        .iter()
        .any(|marker| text.contains(marker))
    {
        return Err("synthetic credential in diagnostics".into());
    }
    Ok(())
}

pub(super) fn diagnostics(mut log: File) -> Check<String> {
    let mut output = String::new();
    log.rewind()
        .and_then(|_| log.read_to_string(&mut output))
        .map_err(|_| "read diagnostics".to_owned())?;
    clean(&output)?;
    Ok(output)
}

pub(super) fn run(root: &Path, name: &str, cmd: &mut Command) -> Check<(ExitStatus, String)> {
    let log = tempfile::tempfile_in(root).map_err(|_| "create diagnostic file")?;
    let capture = || log.try_clone().map_err(|_| "capture diagnostics");
    let mut child = cmd
        .stdout(capture()?)
        .stderr(capture()?)
        .spawn()
        .map_err(|e| format!("{name}: spawn ({:?})", e.kind()))?;
    let status = wait(&mut child);
    match (status, diagnostics(log)) {
        (Ok(status), Ok(text)) => Ok((status, text)),
        (Err(error), Err(leak)) => Err(format!("{name}: {error}; {leak}")),
        (Err(error), _) | (_, Err(error)) => Err(format!("{name}: {error}")),
    }
}

fn check_phase(name: &str, control: Option<&str>, code: Option<i32>, text: &str) -> Check {
    if let Some(failure) = control {
        if code == Some(101) && text.lines().any(|line| line == failure) {
            return Ok(());
        }
        return Err(format!(
            "control {name} did not fail as expected ({code:?})"
        ));
    }
    if code != Some(0)
        || !text
            .lines()
            .any(|line| line == format!("vault phase complete: {name}"))
    {
        return Err(format!("phase {name} failed or missing ({code:?})"));
    }
    Ok(())
}

fn test(root: &Path, name: &str, control: Option<&str>) -> Check<String> {
    let program = env::current_exe().map_err(|_| "find daemon test")?;
    test_with(root, &program, name, control)
}

pub(super) fn test_with(
    root: &Path,
    program: &Path,
    name: &str,
    control: Option<&str>,
) -> Check<String> {
    let mut cmd = command(root, program);
    for key in [
        "GITHUB_ACTIONS",
        "GITHUB_REPOSITORY",
        "RUNNER_OS",
        "SYNC_NATIVE_VAULT",
    ] {
        cmd.env(key, env::var_os(key).ok_or("missing runner guard")?);
    }
    cmd.env("RUNNER_TEMP", root.parent().ok_or("invalid scratch path")?)
        .env("SYNC_NATIVE_VAULT_PHASE", name)
        .args([
            "--ignored",
            "--exact",
            "service::auth::vault::native::profiles",
            "--nocapture",
        ]);
    let (status, text) = run(root, name, &mut cmd)?;
    check_phase(name, control, status.code(), &text)?;
    Ok(text)
}

pub(super) fn phase(root: &Path, name: &str) -> Check<String> {
    test(root, name, None)
}

pub(super) fn reload_and_logout(root: &Path) -> Check {
    test(root, "wrong-profile", Some("missing saved upload location"))?;
    test(
        root,
        "unlocked-upload",
        Some("upload location readable while expecting a lock"),
    )?;
    test(
        root,
        "changed-token",
        Some("restore rejected changed identity"),
    )?;
    phase(root, "reload")?;
    test(root, "check-first", Some("credential survived logout"))?;
    for name in ["logout-first", "check-first", "logout-second", "empty"] {
        phase(root, name)?;
    }
    Ok(())
}

#[test]
fn reject_missing_evidence_and_keep_cleanup_failures_redacted() {
    assert!(check_phase("reload", None, Some(0), "running 0 tests").is_err());
    for (name, reason) in [
        ("wrong-profile", "missing saved upload location"),
        (
            "unlocked-upload",
            "upload location readable while expecting a lock",
        ),
        ("check-first", "credential survived logout"),
        ("changed-token", "restore rejected changed identity"),
    ] {
        assert!(check_phase(name, Some(reason), Some(101), "unrelated failure").is_err());
        assert!(check_phase(name, Some(reason), Some(0), reason).is_err());
        assert!(check_phase(name, Some(reason), Some(101), reason).is_ok());
    }
    let failed = finish(clean(UNLOCK), Err("delete keychain".into()));
    assert_eq!(
        failed.unwrap_err(),
        "synthetic credential in diagnostics; cleanup: delete keychain"
    );
}
