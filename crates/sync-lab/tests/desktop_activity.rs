#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::Command as Process;
use std::time::Duration;
use std::{env, fs, io};
use sync_client::{Command, State};
use sync_lab::installed::wait;
use sync_lab::{Lab, Library};

#[test]
#[ignore = "requires SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn activity_follows_a_download_across_cli_pause_and_resume() -> io::Result<()> {
    let view = PathBuf::from(env::var_os("SYNC_LAB_ACTIVITY").expect("set SYNC_LAB_ACTIVITY"));
    assert!(view.is_absolute(), "SYNC_LAB_ACTIVITY must be absolute");
    let name = format!("Reef-{}", std::process::id());
    let mut library = Library::new(364);
    let remote = library.folder(0, "Dive footage");
    let file = library.file(remote, "coral.mkv", 1_000_000);
    let expected = library.bytes(file)?;
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    let local = lab.local("dives")?;
    lab.cloud.hold();
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair(&name, &local, remote)?;

    let cli = |action: &str| -> io::Result<()> {
        let output = Process::new(env!("CARGO_BIN_EXE_lab-cli"))
            .env_clear()
            .arg("--profile")
            .arg(lab.profile())
            .args(["folders", action, &name])
            .output()?;
        assert!(output.status.success(), "{action}: {output:?}");
        Ok(())
    };
    let state = || -> io::Result<_> {
        let folders = daemon.call(Command::Snapshot)?.folders.expect("folders");
        Ok(folders.pairs[0].state)
    };
    let render = |wanted: State, label: &str| -> io::Result<()> {
        wait(label, || Ok(state()? == Some(wanted)))?;
        let dir = tempfile::tempdir()?;
        let tree = dir.path().join("activity.json");
        let snap = dir.path().join("activity.png");
        let mut command = Process::new("timeout");
        command.args(["-k", "5s", "60s"]).arg(&view);
        command.env_clear().env("HOME", dir.path());
        for key in [
            "PATH",
            "DISPLAY",
            "XAUTHORITY",
            "WAYLAND_DISPLAY",
            "XDG_RUNTIME_DIR",
        ] {
            if let Some(value) = env::var_os(key) {
                command.env(key, value);
            }
        }
        let status = command
            .env("SYNC_ACTIVITY_PROFILE", lab.profile())
            .args(["--frames", "120", "--tree"])
            .arg(&tree)
            .arg("--snap")
            .arg(&snap)
            .status()?;
        assert!(status.success(), "{label}: {status}");
        assert_eq!(state()?, Some(wanted), "after closing {label}");
        let json: serde_json::Value = serde_json::from_slice(&fs::read(tree)?)?;
        let text = json.to_string();
        for value in [name.as_str(), label] {
            assert!(text.contains(value), "{label}: missing {value} in {text}");
        }
        assert!(fs::read(snap)?.starts_with(b"\x89PNG\r\n\x1a\n"));
        Ok(())
    };

    render(State::Downloading, "Downloading")?;
    cli("pause")?;
    render(State::Paused, "Paused")?;
    cli("resume")?;
    render(State::Downloading, "Downloading")?;
    lab.cloud.release();
    render(State::UpToDate, "Up to date")?;
    assert!(fs::read(local.join("coral.mkv"))? == expected);
    Ok(())
}
