#![cfg(any(target_os = "macos", target_os = "linux", windows))]

use serde_json::{Value, json};
use std::process::Command;
use std::{fs, io};

#[test]
fn replay_interrupted_rename_in_fresh_scratch() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let scratch = root.path().join("temp");
    fs::create_dir(&scratch)?;
    fs::create_dir(root.path().join("xtask"))?;
    for name in ["Cargo.toml", "xtask/Cargo.toml"] {
        fs::write(root.path().join(name), [])?;
    }
    fs::write(root.path().join(".archive-revision"), "a".repeat(40))?;
    let invoke = |args: &[&str], code, ambient: bool| -> io::Result<Value> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_xtask"));
        command.env_clear();
        #[cfg(windows)]
        command.env("SystemRoot", std::env::var_os("SystemRoot").unwrap());
        if ambient {
            command.env("PUTIO_TOKEN", "synthetic");
        }
        let output = command
            .current_dir(root.path())
            .env("TMPDIR", &scratch)
            .env("TMP", &scratch)
            .env("TEMP", &scratch)
            .args(args)
            .arg("--json")
            .output()?;
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        assert_eq!(fs::read_dir(&scratch)?.count(), 0);
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let run = |args: &[&str], code| invoke(args, code, false);
    let initial = [
        "scenario",
        "rename-recovery",
        "--seed",
        "73",
        "--bundle",
        "input.json",
    ];
    let replay = ["replay", "input.json", "--scenario", "rename-recovery"];
    assert_eq!(invoke(&initial, 3, true)?["status"], "blocked");
    assert!(!root.path().join("input.json").try_exists()?);
    let report = run(&initial, 0)?;
    println!("{report}");
    assert_eq!(report["status"], "passed");
    assert_eq!(report["input"]["seed"], 73);
    assert_eq!(report["checkpoint_recovered"], true);
    assert_eq!(report["substitution_refused"], true);
    assert_eq!(report["delete_sharing_checked"], cfg!(windows));
    assert_eq!(run(&replay, 0)?, report);
    let path = root.path().join("input.json");
    let original = fs::read(&path)?;
    assert_eq!(run(&initial, 3)?["status"], "blocked");
    assert_eq!(fs::read(&path)?, original);
    for key in ["revision", "control", "fault", "path"] {
        let mut altered = report["input"].clone();
        altered[key] = json!("unexpected");
        fs::write(&path, serde_json::to_vec(&altered)?)?;
        assert_eq!(run(&replay, 3)?["status"], "blocked");
    }
    fs::write(&path, [b' '; 1025])?;
    assert_eq!(run(&replay, 3)?["status"], "blocked");
    root.close()
}
