#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::Command as Process;
use std::time::Duration;
use std::{env, fs, io};
use sync_client::{Command, State};
use sync_lab::installed::wait;
use sync_lab::{Lab, Library};

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn activity_follows_a_download_across_cli_pause_and_resume() -> io::Result<()> {
    assert!(env::var("XAUTHORITY").is_ok_and(|path| path.contains("/xvfb-run.")));
    let view = PathBuf::from(env::var_os("SYNC_LAB_ACTIVITY").expect("set SYNC_LAB_ACTIVITY"));
    assert!(view.is_absolute(), "SYNC_LAB_ACTIVITY must be absolute");
    let name = format!("Reef-{}", std::process::id());
    let mut library = Library::new(364);
    let remote = library.folder(0, "Dive footage");
    let file = library.file(remote, "coral.mkv", 1_000_000);
    library.file(remote, "coral.srt", 48_000);
    library.file(remote, "reef.mkv", 640_000);
    library.file(remote, "reef.srt", 31_000);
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
        if wanted != State::Paused {
            for file in ["coral.mkv", "coral.srt", "reef.mkv", "reef.srt"] {
                assert!(text.contains(file), "{label}: missing {file} in {text}");
            }
            let action = if wanted == State::Downloading {
                "Waiting to download"
            } else {
                "Downloaded"
            };
            assert!(text.contains(action), "{label}: missing {action} in {text}");
        }
        assert!(fs::read(snap)?.starts_with(b"\x89PNG\r\n\x1a\n"));
        Ok(())
    };

    render(State::Downloading, "Downloading")?;
    cli("pause")?;
    render(State::Paused, "Paused")?;
    cli("resume")?;
    render(State::Downloading, "Downloading")?;

    // Keep one real window open through changes from both clients.
    let mut window = Process::new(&view)
        .env("SYNC_ACTIVITY_PROFILE", lab.profile())
        .spawn()?;
    let pid = window.id().to_string();
    let found = Process::new("timeout")
        .args([
            "15",
            "xdotool",
            "search",
            "--sync",
            "--onlyvisible",
            "--pid",
            &pid,
        ])
        .output()?;
    assert!(found.status.success(), "{found:?}");
    let id = String::from_utf8(found.stdout).unwrap();
    let title = |label: &str| -> io::Result<()> {
        let expected = format!("put.io Sync · {label}");
        eprintln!("waiting for {expected}");
        wait(&expected, || {
            let output = Process::new("xdotool")
                .args(["getwindowname", id.trim()])
                .output()?;
            assert!(output.status.success(), "{output:?}");
            Ok(String::from_utf8_lossy(&output.stdout).trim() == expected)
        })
    };
    let keys = |keys: &[&str]| -> io::Result<()> {
        assert!(
            Process::new("xdotool")
                .args(["windowfocus", "--sync", id.trim(), "key"])
                .args(keys)
                .status()?
                .success()
        );
        Ok(())
    };
    title("Downloading")?;
    keys(&["Tab", "Tab", "Tab", "Tab", "Return"])?;
    title("Paused")?;
    assert_eq!(state()?, Some(State::Paused));
    keys(&["Return"])?;
    title("Downloading")?;
    assert_eq!(state()?, Some(State::Downloading));
    cli("pause")?;
    title("Paused")?;
    cli("resume")?;
    title("Downloading")?;
    keys(&["ctrl+q"])?;
    wait("Quit Desktop", || Ok(window.try_wait()?.is_some()))?;
    assert!(window.wait()?.success());
    assert_eq!(state()?, Some(State::Downloading));
    lab.cloud.release();
    render(State::UpToDate, "Up to date")?;
    assert!(fs::read(local.join("coral.mkv"))? == expected);
    Ok(())
}
