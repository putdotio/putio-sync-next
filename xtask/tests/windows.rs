#![cfg(windows)]

use serde_json::Value;
use std::io;
use std::process::{Command, Stdio};
use sync_testkit::runner::WINDOWS_REMEDY;

fn run(args: &[&str], code: i32) -> io::Result<Vec<Value>> {
    let scratch = tempfile::tempdir()?;
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
        .env("TMP", scratch.path())
        .env("TEMP", scratch.path())
        .args(args)
        .arg("--json")
        .stderr(if args.first() == Some(&"replay") {
            Stdio::piped()
        } else {
            Stdio::inherit()
        })
        .output()?;
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("private-input"));
    }
    assert_eq!(output.status.code(), Some(code));
    assert_eq!(scratch.path().read_dir()?.count(), 0, "scratch leaked");
    scratch.close()?;
    let lines = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    lines
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

#[test]
fn usage_precedes_the_windows_blocker() -> io::Result<()> {
    for args in [
        &["doctor", "--invalid"][..],
        &["scenario", "shared-state", "--seed", "invalid"],
        &["replay", "private-input", "--seed", "42"],
    ] {
        let reports = run(args, 2)?;
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0]["status"], "usage");
    }
    let scenario = run(&["scenario", "shared-state", "--seed", "42"], 3)?;
    assert_eq!(scenario.len(), 1);
    let blocked = &scenario[0];
    println!("{blocked}");
    assert_eq!(blocked["version"], 2);
    assert_eq!(blocked["check"], "runner");
    assert_eq!(blocked["scenario"], "shared-state");
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(blocked["message"], WINDOWS_REMEDY);
    Ok(())
}

#[test]
fn replay_reports_missing_clients_before_opening_bundles() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let input = dir.path().join("private-input");
    let output = dir.path().join("result.json");
    let reports = run(
        &[
            "replay",
            input.to_str().unwrap(),
            "--bundle",
            output.to_str().unwrap(),
        ],
        3,
    )?;
    assert_eq!(
        reports,
        [serde_json::json!({
            "version": 2, "check": "runner", "action": "replay",
            "status": "blocked", "message": WINDOWS_REMEDY
        })]
    );
    assert_eq!(dir.path().read_dir()?.count(), 0);
    dir.close()
}

#[test]
#[ignore = "requires hosted NTFS, file symlink privileges and the runner disk budget"]
fn ntfs_capabilities_do_not_enable_shared_state() -> io::Result<()> {
    let mut reports = run(&["doctor"], 1)?;
    let runner = reports.pop().expect("missing runner evidence");
    println!("{runner}");
    assert_eq!(runner["version"], 2);
    assert_eq!(runner["check"], "runner");
    assert_eq!(runner["status"], "blocked");
    assert_eq!(runner["message"], WINDOWS_REMEDY);
    assert!(reports.iter().any(|row| row["check"] == "dependencies"));
    assert!(reports.iter().all(|row| row["status"] == "passed"));
    let caps = &runner["capabilities"];
    assert_eq!(caps["os"], "windows");
    assert_eq!(caps["arch"], std::env::consts::ARCH);
    assert_eq!(caps["filesystem"], "NTFS");
    for name in [
        "pty",
        "unix_socket",
        "private_profile",
        "executable",
        "desktop_session_detected",
    ] {
        assert_eq!(caps.get(name), Some(&Value::Null), "{name}");
    }
    for name in [
        "loopback",
        "disk",
        "file_symlink",
        "directory_junction",
        "rename_sharing",
        "cleanup",
    ] {
        assert_eq!(caps[name], true, "{name}");
    }
    for name in ["interactive_desktop", "volume_mount", "installed_client"] {
        assert_eq!(caps[name], false, "{name}");
    }
    Ok(())
}
