#![cfg(windows)]

use serde_json::Value;
use std::io;
use std::process::Command;

#[test]
fn ntfs_capabilities_do_not_enable_shared_state() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let run = |args: &[&str], code| -> io::Result<Vec<Value>> {
        let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
            .env("TMP", scratch.path())
            .env("TEMP", scratch.path())
            .args(args)
            .arg("--json")
            .output()?;
        assert_eq!(output.status.code(), Some(code));
        assert_eq!(scratch.path().read_dir()?.count(), 0, "scratch leaked");
        let lines = String::from_utf8(output.stdout).map_err(io::Error::other)?;
        lines
            .lines()
            .map(|line| Ok(serde_json::from_str(line)?))
            .collect()
    };
    let mut reports = run(&["doctor"], 1)?;
    let runner = reports.pop().expect("missing runner evidence");
    println!("{runner}");
    assert_eq!(runner["version"], 2);
    assert_eq!(runner["check"], "runner");
    assert_eq!(runner["status"], "blocked");
    assert!(
        runner["message"]
            .as_str()
            .is_some_and(|s| s.contains("Windows clients and IPC"))
    );
    assert!(reports.iter().any(|row| row["check"] == "dependencies"));
    assert!(reports.iter().all(|row| row["status"] == "passed"));
    let caps = &runner["capabilities"];
    assert_eq!(caps["os"], "windows");
    assert_eq!(caps["arch"], std::env::consts::ARCH);
    assert_eq!(caps["filesystem"], "NTFS");
    assert_eq!(caps.get("desktop_session_detected"), Some(&Value::Null));
    for name in [
        "loopback",
        "disk",
        "file_symlink",
        "rename_sharing",
        "cleanup",
    ] {
        assert_eq!(caps[name], true, "{name}");
    }
    for name in [
        "unix_socket",
        "private_profile",
        "interactive_desktop",
        "volume_mount",
        "installed_client",
    ] {
        assert_eq!(caps[name], false, "{name}");
    }
    let scenario = run(&["scenario", "shared-state", "--seed", "42"], 3)?;
    assert_eq!(scenario.len(), 1);
    let blocked = &scenario[0];
    println!("{blocked}");
    assert_eq!(blocked["version"], 2);
    assert_eq!(blocked["check"], "runner");
    assert_eq!(blocked["scenario"], "shared-state");
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(blocked["message"], runner["message"]);
    scratch.close()
}
