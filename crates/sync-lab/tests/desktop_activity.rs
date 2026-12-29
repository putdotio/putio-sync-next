#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, io};
use sync_client::{Action, ActivityState, Command, State};
use sync_lab::installed::wait;
use sync_lab::{ACCOUNT, Lab, Library};

fn activity() -> PathBuf {
    assert!(env::var("XAUTHORITY").is_ok_and(|path| path.contains("/xvfb-run.")));
    let view = PathBuf::from(env::var_os("SYNC_LAB_ACTIVITY").expect("set SYNC_LAB_ACTIVITY"));
    assert!(view.is_absolute(), "SYNC_LAB_ACTIVITY must be absolute");
    view
}

fn isolated(program: &Path, home: &Path) -> Process {
    let mut command = Process::new(program);
    command.env_clear().env("HOME", home).env("LANG", "C.UTF-8");
    for key in ["PATH", "DISPLAY", "XAUTHORITY", "XDG_RUNTIME_DIR"] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
    command
}

struct Window {
    child: Child,
    home: tempfile::TempDir,
    id: String,
}

impl Window {
    fn open(lab: &Lab, destination: Option<&Path>) -> io::Result<Self> {
        let home = tempfile::tempdir()?;
        let mut command = isolated(&activity(), home.path());
        command.env("SYNC_ACTIVITY_PROFILE", lab.profile());
        if let Some(path) = destination {
            command.env("SYNC_ACTIVITY_DESTINATION", path);
        }
        Self::launch(command, home)
    }

    fn sign_in(lab: &Lab) -> io::Result<Self> {
        let home = tempfile::tempdir()?;
        // Record only that a browser was requested, never its arguments.
        let opener = home.path().join("xdg-open");
        fs::write(&opener, "#!/bin/sh\n: > \"$HOME/browser-opened\"\n")?;
        fs::set_permissions(&opener, fs::Permissions::from_mode(0o700))?;
        fs::hard_link(&opener, home.path().join("gio"))?;
        let mut command = isolated(&activity(), home.path());
        command
            .env("SYNC_ACTIVITY_PROFILE", lab.profile())
            .env("PATH", home.path())
            .env("BROWSER", opener)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let window = Self::launch(command, home)?;
        window.title("Sign in")?;
        Ok(window)
    }

    fn launch(mut command: Process, home: tempfile::TempDir) -> io::Result<Self> {
        let mut window = Self {
            child: command.spawn()?,
            home,
            id: String::new(),
        };
        window.id = window.xdotool(&[
            "search",
            "--sync",
            "--onlyvisible",
            "--limit",
            "1",
            "--pid",
            &window.child.id().to_string(),
        ])?;
        Ok(window)
    }

    fn xdotool(&self, args: &[&str]) -> io::Result<String> {
        let output = isolated(Path::new("timeout"), self.home.path())
            .args(["15", "xdotool"])
            .args(args)
            .output()?;
        assert!(output.status.success(), "{args:?}: {output:?}");
        Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end_matches('\n')
            .to_owned())
    }

    fn current_title(&self) -> io::Result<String> {
        self.xdotool(&["getwindowname", &self.id])
    }

    fn title(&self, label: &str) -> io::Result<()> {
        let expected = format!("put.io Sync · {label}");
        eprintln!("waiting for {expected}");
        wait(&expected, || Ok(self.current_title()? == expected))
    }

    fn keys(&self, keys: &[&str]) -> io::Result<()> {
        let mut args = vec!["windowfocus", "--sync", self.id.as_str(), "key"];
        args.extend_from_slice(keys);
        self.xdotool(&args).map(drop)
    }

    fn request_link(&self, lab: &Lab) -> io::Result<String> {
        assert!(lab.cloud.pending_code().is_err(), "unsolicited device code");
        self.keys(&["Tab", "Return"])?;
        self.title("Link device")?;
        lab.cloud.pending_code()
    }

    fn quit(mut self) -> io::Result<()> {
        self.keys(&["ctrl+q"])?;
        wait("Quit Desktop", || Ok(self.child.try_wait()?.is_some()))?;
        assert!(self.child.wait()?.success());
        assert!(!self.home.path().join("browser-opened").try_exists()?);
        Ok(())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn checked_link(lab: &Lab) -> bool {
    lab.cloud
        .take_requests()
        .iter()
        .any(|line| line.contains("/oauth2/oob/code/"))
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn escape_waits_for_an_outstanding_approval_before_reporting_the_account() -> io::Result<()> {
    for approved in [false, true] {
        let lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), Library::new(364))?;
        let daemon = lab.daemon()?;
        let window = Window::sign_in(&lab)?;
        let code = window.request_link(&lab)?;
        if approved {
            lab.cloud.approve(&code)?;
        }
        // Delay just the response to Check, so Escape arrives after submission.
        lab.cloud.set_link(sync_lab::Link {
            delay: Duration::from_secs(2),
            pace: Duration::ZERO,
        });
        wait("device check in progress", || Ok(checked_link(&lab)))?;
        lab.cloud.set_link(sync_lab::Link {
            delay: Duration::ZERO,
            pace: Duration::ZERO,
        });
        window.keys(&["Escape", "Escape"])?;
        window.title("Checking approval")?;
        window.title(if approved {
            "Choose folders"
        } else {
            "Sign in"
        })?;
        assert_eq!(
            daemon.call(Command::Snapshot)?.account,
            approved.then_some(ACCOUNT)
        );
        assert!(!checked_link(&lab));
        window.quit()?;
    }
    Ok(())
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn escape_stops_an_active_device_link_even_if_approved_later() -> io::Result<()> {
    let lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), Library::new(364))?;
    let daemon = lab.daemon()?;
    let window = Window::sign_in(&lab)?;
    let code = window.request_link(&lab)?;
    wait("first device code check", || Ok(checked_link(&lab)))?;
    window.keys(&["Escape"])?;
    window.title("Sign in")?;
    lab.cloud.approve(&code)?;
    // The daemon allows another check two seconds after the last one.
    let cancelled = Instant::now();
    wait("past the next device code check", || {
        assert_eq!(window.current_title()?, "put.io Sync · Sign in");
        assert!(daemon.call(Command::Snapshot)?.account.is_none());
        assert!(!checked_link(&lab), "continued checking after Escape");
        Ok(cancelled.elapsed() >= Duration::from_secs(3))
    })?;
    window.quit()
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn an_expired_link_can_be_replaced_and_approved() -> io::Result<()> {
    let lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), Library::new(364))?;
    let daemon = lab.daemon()?;
    let window = Window::sign_in(&lab)?;
    let expired = window.request_link(&lab)?;
    lab.cloud.take_requests();
    lab.cloud.expire_code(&expired)?;
    window.title("Link expired")?;
    assert!(checked_link(&lab), "never checked the expired code");
    assert!(daemon.call(Command::Snapshot)?.account.is_none());
    let fresh = window.request_link(&lab)?;
    assert!(fresh != expired, "reissued the expired device code");
    lab.cloud.approve(&fresh)?;
    window.title("Choose folders")?;
    wait("first folder listing after sign-in", || {
        let snapshot = daemon.call(Command::Snapshot)?;
        assert_eq!(snapshot.account, Some(ACCOUNT));
        let Some(folders) = snapshot.folders else {
            return Ok(false);
        };
        assert!(folders.pairs.is_empty());
        Ok(true)
    })?;
    window.quit()
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn activity_follows_a_download_across_cli_pause_and_resume() -> io::Result<()> {
    let view = activity();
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
        let mut command = isolated(Path::new("timeout"), dir.path());
        command.args(["-k", "5s", "60s"]).arg(&view);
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
        assert_eq!(
            text.contains("Reveal "),
            wanted == State::UpToDate,
            "{label}: unexpected reveal availability in {text}"
        );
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
    let window = Window::open(&lab, None)?;
    window.title("Downloading")?;
    window.keys(&["Tab", "Tab", "Tab", "Tab", "Return"])?;
    window.title("Paused")?;
    assert_eq!(state()?, Some(State::Paused));
    window.keys(&["Return"])?;
    window.title("Downloading")?;
    assert_eq!(state()?, Some(State::Downloading));
    cli("pause")?;
    window.title("Paused")?;
    cli("resume")?;
    window.title("Downloading")?;
    window.quit()?;
    assert_eq!(state()?, Some(State::Downloading));
    lab.cloud.release();
    render(State::UpToDate, "Up to date")?;
    assert!(fs::read(local.join("coral.mkv"))? == expected);
    Ok(())
}

fn lab_cli(lab: &Lab, args: &[&str]) -> io::Result<Vec<u8>> {
    let output = Process::new(env!("CARGO_BIN_EXE_lab-cli"))
        .env_clear()
        .arg("--profile")
        .arg(lab.profile())
        .args(args)
        .output()?;
    assert!(output.status.success(), "{args:?}: {output:?}");
    Ok(output.stdout)
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn network_edits_keep_the_download_running_and_respect_a_newer_cli_limit() -> io::Result<()> {
    let mut library = Library::new(364);
    let remote = library.folder(0, "Dives");
    let file = library.file(remote, "reef.mkv", 640_000);
    let expected = library.bytes(file)?;
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    let local = lab.local("dives")?;
    lab.cloud.hold();
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("Dives", &local, remote)?;
    wait("first block received", || {
        let folders = daemon.call(Command::Snapshot)?.folders.unwrap();
        Ok(folders.pairs[0].downloads.unwrap_or_default().received > 0)
    })?;
    let initial = daemon.call(Command::Snapshot)?;
    let token = initial.folders.unwrap().activity[0].cancel.clone().unwrap();
    let check = |revision, kib| -> io::Result<()> {
        let snapshot = daemon.call(Command::Snapshot)?;
        assert_eq!(snapshot.revision, revision);
        assert_eq!(snapshot.download_limit_kib, kib);
        let folders = snapshot.folders.unwrap();
        assert_eq!(folders.activity[0].cancel.as_ref(), Some(&token));
        Ok(())
    };
    let window = Window::open(&lab, None)?;
    let open = || {
        window.title("Downloading")?;
        window.keys(&["ctrl+comma"])?;
        window.title("Network")
    };
    open()?;
    window.keys(&["Tab", "ctrl+a", "0", "Return"])?;
    window.title("Network")?;
    check(initial.revision, initial.download_limit_kib)?;
    window.keys(&["ctrl+a", "5", "1", "2"])?;
    let socket = lab.profile().join(sync_client::SOCKET);
    let away = socket.with_extension("away");
    fs::rename(&socket, &away)?;
    window.title("Waiting for Sync")?;
    window.keys(&["Return"])?;
    fs::rename(&away, &socket)?;
    window.title("Network")?;
    check(initial.revision, initial.download_limit_kib)?;
    window.keys(&["Return"])?;
    window.title("Downloading")?;
    let saved = initial.revision + 1;
    check(saved, 512)?;
    let status: serde_json::Value = serde_json::from_slice(&lab_cli(&lab, &["status", "--json"])?)?;
    assert_eq!(status["folders"][0]["state"], "downloading");

    open()?;
    window.keys(&["Tab", "ctrl+a", "2", "5", "6"])?;
    lab_cli(&lab, &["set-limit", "768", &saved.to_string()])?;
    window.title("Settings changed")?;
    let unchanged = |title: &str| {
        let start = Instant::now();
        wait("CLI limit survives Return", || {
            assert_eq!(window.current_title()?, format!("put.io Sync · {title}"));
            check(saved + 1, 768)?;
            Ok(start.elapsed() >= Duration::from_millis(500))
        })
    };
    window.keys(&["Return"])?;
    unchanged("Settings changed")?;
    window.keys(&["Escape"])?;

    open()?;
    window.keys(&["Tab", "Tab", "Tab", "Return"])?;
    unchanged("Network")?;
    window.keys(&["ctrl+Return"])?;
    window.title("Downloading")?;
    check(saved + 2, 1_048_576)?;
    for (revision, keys, expected_limit) in [
        (saved + 3, &["Tab", "2", "5", "6", "Return"][..], Some(256)),
        (
            saved + 4,
            &["Tab", "Tab", "Return", "ctrl+Return"][..],
            None,
        ),
    ] {
        open()?;
        window.keys(&["Tab", "Tab", "Return"])?;
        window.title("Folder Limit")?;
        window.keys(keys)?;
        window.title("Downloading")?;
        check(revision, 1_048_576)?;
        let folders = daemon.call(Command::Snapshot)?.folders.unwrap();
        assert_eq!(folders.pairs[0].download_limit_kib, expected_limit);
    }
    lab.cloud.release();
    window.title("Up to date")?;
    assert!(fs::read(local.join("reef.mkv"))? == expected);
    window.quit()
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn selected_folder_can_rejoin_the_shared_limit_and_rejects_a_stale_save() -> io::Result<()> {
    let mut library = Library::new(364);
    let dives = library.folder(0, "Dives");
    let reefs = library.folder(0, "Reefs");
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    let daemon = lab.headless(&lab.cloud.token())?;
    let shared = daemon.call(Command::SetLimit {
        revision: daemon.call(Command::Snapshot)?.revision,
        kib: 1024,
    })?;
    let config = format!(
        "download_limit_kib = 1024\n\
         [folders.{ACCOUNT}.pairs.Dives]\nlocal = {:?}\nremote = {dives}\nmode = 'download'\ndownload_limit_kib = 128\n\
         [folders.{ACCOUNT}.pairs.Reefs]\nlocal = {:?}\nremote = {reefs}\nmode = 'download'\n",
        lab.local("dives")?,
        lab.local("reefs")?,
    );
    let preview = daemon.call(Command::Preview {
        account: ACCOUNT,
        revision: shared.revision,
        config,
    })?;
    let token = preview.folders.unwrap().preview.unwrap().token;
    let initial = daemon.call(Command::Apply { token })?.revision;
    let check = |revision, shared, reefs| -> io::Result<()> {
        let snapshot = daemon.call(Command::Snapshot)?;
        assert_eq!(snapshot.revision, revision);
        assert_eq!(snapshot.download_limit_kib, shared);
        let folders = snapshot.folders.unwrap();
        let limits = folders
            .pairs
            .iter()
            .map(|p| (p.name.as_str(), p.download_limit_kib));
        assert_eq!(
            limits.collect::<Vec<_>>(),
            [("Dives", Some(128)), ("Reefs", reefs)]
        );
        Ok(())
    };

    let window = Window::open(&lab, None)?;
    let open = || {
        window.keys(&["ctrl+comma"])?;
        window.title("Network")?;
        window.keys(&["Tab", "Tab", "Return"])?;
        window.title("Folder Limit")
    };
    // The connecting window also says Activity. Network requires a folder snapshot.
    wait("Network ready", || {
        window.keys(&["ctrl+comma"])?;
        Ok(window.current_title()? == "put.io Sync · Network")
    })?;
    window.keys(&["Escape"])?;
    window.title("Activity")?;
    window.keys(&["Tab", "Tab", "Tab", "Tab", "Tab", "Return"])?; // Next Folder
    open()?;
    window.keys(&["Tab", "ctrl+a", "5", "1", "2", "Return"])?;
    window.title("Activity")?;
    check(initial + 1, 1024, Some(512))?;

    open()?;
    window.keys(&["Tab", "ctrl+a", "BackSpace", "Return", "Escape"])?;
    window.title("Activity")?;
    check(initial + 1, 1024, Some(512))?;

    open()?;
    window.keys(&["Tab", "Tab", "Return"])?;
    window.title("Folder Limit")?;
    check(initial + 1, 1024, Some(512))?;
    window.keys(&["ctrl+Return"])?;
    window.title("Activity")?;
    check(initial + 2, 1024, None)?;

    window.keys(&["ctrl+comma"])?;
    window.title("Network")?;
    window.keys(&["Tab", "ctrl+a", "7", "6", "8", "Return"])?;
    window.title("Activity")?;
    check(initial + 3, 768, None)?;

    open()?;
    window.keys(&["Tab", "ctrl+a", "2", "5", "6"])?;
    lab_cli(
        &lab,
        &[
            "folders",
            "limit",
            &ACCOUNT.to_string(),
            &(initial + 3).to_string(),
            "Reefs",
            "384",
        ],
    )?;
    window.title("Settings changed")?;
    window.keys(&["Return", "ctrl+Return"])?;
    window.title("Settings changed")?;
    window.keys(&["Escape"])?;
    window.title("Activity")?;
    check(initial + 4, 768, Some(384))?;
    window.quit()
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn activity_waits_for_the_original_folder_before_resuming() -> io::Result<()> {
    let mut library = Library::new(364);
    let remote = library.folder(0, "Documentaries");
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    lab.downloads = Some((1, Duration::from_secs(1)));
    let local = lab.local("archive")?;
    let away = local.with_file_name("away");
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("Documentaries", &local, remote)?;
    let window = Window::open(&lab, None)?;
    window.title("Up to date")?;
    fs::rename(&local, &away)?;
    window.title("Folder unavailable")?;
    assert!(!local.try_exists()?);
    fs::create_dir(&local)?;
    let replacement = daemon.call(Command::Folders)?.folders.unwrap();
    assert!(replacement.pairs[0].unavailable.is_some());
    assert!(!replacement.pairs[0].paused);
    lab.cloud.take_requests();
    let expected = lab.cloud.library(|library| {
        let file = library.file(remote, "reef.mkv", 32_768);
        library.bytes(file)
    })?;
    // Force a fresh comparison while the replacement is present and unpaused.
    let refused = daemon.plan("Documentaries").unwrap_err();
    assert_eq!(Some(refused.to_string()), replacement.pairs[0].unavailable);
    let listing = format!("GET /v2/files/list?parent_id={remote}&");
    let requests = lab.cloud.take_requests();
    assert!(
        requests.iter().any(|r| r.starts_with(&listing)),
        "{requests:?}"
    );
    assert!(!requests.iter().any(|r| r.contains("/download")));
    window.keys(&["Tab", "Tab", "Tab", "Tab", "Return"])?;
    wait("pause while disconnected", || {
        let folders = daemon.call(Command::Snapshot)?.folders.unwrap();
        Ok(folders.pairs[0].paused && folders.pairs[0].unavailable.is_some())
    })?;
    assert!(fs::read_dir(&local)?.next().is_none());
    fs::remove_dir(&local)?;
    fs::rename(&away, &local)?;
    window.title("Paused")?;
    assert!(!local.join("reef.mkv").try_exists()?);
    assert!(
        !lab.cloud
            .take_requests()
            .iter()
            .any(|r| r.contains("/download"))
    );
    window.xdotool(&[
        "mousemove",
        "--window",
        &window.id,
        "495",
        "60",
        "click",
        "1",
    ])?;
    wait("download into the original folder", || {
        local.join("reef.mkv").try_exists()
    })?;
    window.title("Up to date")?;
    assert!(fs::read(local.join("reef.mkv"))? == expected);
    window.quit()?;
    assert!(!daemon.call(Command::Snapshot)?.folders.unwrap().pairs[0].paused);
    Ok(())
}

#[test]
fn an_old_button_cannot_cancel_a_resumed_worker() -> io::Result<()> {
    let mut library = Library::new(364);
    let remote = library.folder(0, "Dives");
    let file = library.file(remote, "reef.mkv", 640_000);
    let expected = library.bytes(file)?;
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    let local = lab.local("dives")?;
    lab.cloud.hold();
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("Dives", &local, remote)?;
    let started = || {
        Ok(lab
            .cloud
            .take_requests()
            .iter()
            .any(|r| r.starts_with("GET https://s1.put.io/download/")))
    };
    wait("original worker", started)?;
    let snapshot = daemon.call(Command::Snapshot)?;
    let token = snapshot.folders.unwrap().activity[0]
        .cancel
        .clone()
        .unwrap();
    daemon.kill()?;
    let daemon = lab.headless(&lab.cloud.token())?;
    wait("resumed worker", started)?;
    assert_eq!(daemon.call(Command::Snapshot)?.revision, snapshot.revision);
    assert!(
        daemon
            .call(Command::CancelDownload {
                account: ACCOUNT,
                revision: snapshot.revision,
                name: "Dives".into(),
                token,
            })
            .is_err(),
        "old button cancelled the resumed worker"
    );
    lab.cloud.release();
    wait("resumed file", || local.join("reef.mkv").try_exists())?;
    assert!(fs::read(local.join("reef.mkv"))? == expected);
    Ok(())
}

#[test]
fn cancelling_a_running_download_returns_live_activity() -> io::Result<()> {
    check_cancel_reply(2)
}

#[test]
fn cancelling_a_queued_download_returns_live_activity() -> io::Result<()> {
    check_cancel_reply(1)
}

fn check_cancel_reply(workers: usize) -> io::Result<()> {
    let mut library = Library::new(364);
    let remote = library.folder(0, "Dives");
    library.file(remote, "reef.mkv", 640_000);
    library.file(remote, "coral.mkv", 320_000);
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    lab.downloads = Some((workers, Duration::from_secs(3600)));
    let local = lab.local("dives")?;
    lab.cloud.hold();
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("Dives", &local, remote)?;
    let mut requests = 0;
    wait("all download workers held", || {
        requests += lab
            .cloud
            .take_requests()
            .iter()
            .filter(|line| line.starts_with("GET https://s1.put.io/download/"))
            .count();
        if requests != workers {
            return Ok(false);
        }
        // Cloud::hold lets the first block through. Seeing the GET alone
        // doesn't mean the daemon has counted those bytes yet.
        let folders = daemon.call(Command::Snapshot)?.folders.unwrap();
        let progress = folders.pairs[0].downloads.unwrap_or_default();
        Ok(progress.running == workers as u64 && progress.received == workers as u64 * 16 * 1024)
    })?;

    let snapshot = daemon.call(Command::Snapshot)?;
    let rows = snapshot.folders.expect("folders").activity;
    let [sibling, target] = rows.as_slice() else {
        panic!("expected two downloads: {rows:?}");
    };
    let ActivityState::Downloading { received, total } = sibling.state else {
        panic!("expected a running sibling: {sibling:?}");
    };
    assert!(sibling.cancel.is_some());
    assert_ne!(sibling.path, target.path);
    if workers == 1 {
        assert!(matches!(target.state, ActivityState::Waiting { .. }));
    } else {
        assert!(matches!(target.state, ActivityState::Downloading { .. }));
    }

    let reply = daemon.call(Command::CancelDownload {
        account: ACCOUNT,
        revision: snapshot.revision,
        name: "Dives".into(),
        token: target.cancel.clone().expect("Cancel download"),
    })?;
    assert_eq!(reply.account, Some(ACCOUNT));
    assert_eq!(reply.revision, snapshot.revision);
    assert!(reply.cursor > snapshot.cursor);
    assert_eq!(reply.cursor, daemon.call(Command::Snapshot)?.cursor);
    let folders = reply.folders.expect("folders in CancelDownload reply");
    assert_eq!(folders.account, ACCOUNT);
    let [pair] = folders.pairs.as_slice() else {
        panic!("expected the configured pair: {:?}", folders.pairs);
    };
    assert_eq!(pair.name, "Dives");
    assert_eq!(pair.local, local);
    assert_eq!(pair.remote, remote);
    assert_eq!(pair.state, Some(State::Downloading));
    let progress = pair.downloads.expect("sibling progress");
    assert_eq!(progress.running, 1);
    assert_eq!(progress.waiting, 0);
    assert_eq!((progress.received, progress.total), (received, total));
    assert_eq!(folders.activity.as_slice(), std::slice::from_ref(sibling));
    lab.cloud.release();
    Ok(())
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn activity_cancels_only_the_active_download() -> io::Result<()> {
    cancel_download(0, false)
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn activity_cancels_only_the_waiting_download() -> io::Result<()> {
    cancel_download(1, false)
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn cancelling_a_waiting_file_leaves_its_folder_absent_until_restore() -> io::Result<()> {
    cancel_download(1, true)
}

fn cancel_download(row: usize, nested: bool) -> io::Result<()> {
    let mut library = Library::new(364);
    let remote = library.folder(0, "Dives");
    let (first, second) = if nested {
        (
            library.folder(remote, "North"),
            library.folder(remote, "South"),
        )
    } else {
        (remote, remote)
    };
    library.file(first, "reef.mkv", 640_000);
    library.file(second, "coral.mkv", 320_000);
    let files = library.tree(remote);
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    let local = lab.local("dives")?;
    lab.cloud.hold();
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("Dives", &local, remote)?;
    let media = || {
        lab.cloud
            .take_requests()
            .into_iter()
            .filter_map(|line| {
                let request = line.strip_prefix("GET https://s1.put.io/download/")?;
                Some(request.split_whitespace().next()?.parse::<u64>().unwrap())
            })
            .collect::<Vec<_>>()
    };
    let mut requests = Vec::new();
    wait("first media request held", || {
        requests.extend(media());
        Ok(!requests.is_empty())
    })?;
    let window = Window::open(&lab, None)?;
    window.title("Downloading")?;
    let snapshot = daemon.call(Command::Snapshot)?;
    let rows = snapshot.folders.expect("folders").activity;
    assert_eq!(rows.len(), 2);
    assert!(matches!(rows[0].state, ActivityState::Downloading { .. }));
    assert!(matches!(rows[1].state, ActivityState::Waiting { .. }));
    let target = &rows[row];
    let sibling = &rows[1 - row];
    let id = files[&target.path];
    let sibling_id = files[&sibling.path];
    assert_ne!(id, sibling_id);
    assert_eq!(requests, [files[&rows[0].path]]);
    let cancelled = local.join(&target.path);
    if nested {
        assert!(!cancelled.parent().unwrap().try_exists()?);
    }
    let kept = local.join(&sibling.path);
    let expected = lab.cloud.library(|library| library.bytes(id))?;
    let sibling_bytes = lab.cloud.library(|library| library.bytes(sibling_id))?;
    let token = target.cancel.clone().expect("Cancel download");
    assert!(sibling.cancel.is_some());
    for (account, revision, name) in [
        (ACCOUNT + 1, snapshot.revision, "Dives"),
        (ACCOUNT, snapshot.revision + 1, "Dives"),
        (ACCOUNT, snapshot.revision, "Other"),
    ] {
        assert!(
            daemon
                .call(Command::CancelDownload {
                    account,
                    revision,
                    name: name.into(),
                    token: token.clone(),
                })
                .is_err()
        );
    }

    let mut keys = vec!["Tab"; 5 + row];
    keys.push("Return");
    window.keys(&keys)?;
    wait("only the sibling remains active", || {
        assert!(!cancelled.try_exists()?);
        let folders = daemon.call(Command::Snapshot)?.folders.expect("folders");
        Ok(matches!(folders.activity.as_slice(), [file]
            if file.path == sibling.path && matches!(file.state, ActivityState::Downloading { .. })))
    })?;
    assert!(
        daemon
            .call(Command::CancelDownload {
                account: ACCOUNT,
                revision: snapshot.revision,
                name: target.pair.clone(),
                token,
            })
            .is_err(),
        "cancel token was accepted twice"
    );
    // Keep the sibling held across a refresh. Repeating Return after the
    // selected row disappears must not activate the next Cancel button.
    let repeat = Instant::now();
    wait("sibling survives repeated Return", || {
        window.keys(&["Return"])?;
        let folders = daemon.call(Command::Snapshot)?.folders.expect("folders");
        assert!(
            folders
                .activity
                .iter()
                .any(|file| file.path == sibling.path)
        );
        Ok(repeat.elapsed() >= Duration::from_millis(1400))
    })?;
    lab.cloud.release();
    window.title("Up to date")?;
    assert!(!cancelled.try_exists()?);
    if nested {
        assert!(
            !cancelled.parent().unwrap().try_exists()?,
            "Cancel created a folder"
        );
    }
    assert!(fs::read(&kept)? == sibling_bytes);
    let completed = daemon.call(Command::Snapshot)?.folders.expect("folders");
    assert_eq!(completed.activity.len(), 1);
    assert_eq!(completed.activity[0].path, sibling.path);
    assert_eq!(completed.activity[0].state, ActivityState::Downloaded);
    assert!(completed.activity[0].cancel.is_none());
    window.quit()?;
    daemon.kill()?;

    let daemon = lab.headless(&lab.cloud.token())?;
    let plan = daemon.settled_plan("Dives")?;
    let files = if nested {
        assert_eq!(plan[0].action, Action::DeletedInside);
        assert_eq!(plan[0].path, target.path.parent().unwrap());
        assert_eq!(
            plan[0].remote,
            Some(if target.path.starts_with("North") {
                first
            } else {
                second
            })
        );
        &plan[1..]
    } else {
        &plan[..]
    };
    assert_eq!(files.len(), 1, "{plan:?}");
    assert_eq!(files[0].action, Action::Deleted);
    assert_eq!(files[0].remote, Some(id));
    assert_eq!(files[0].path, target.path);
    assert!(!cancelled.try_exists()?);
    if nested {
        assert!(!cancelled.parent().unwrap().try_exists()?);
    }
    assert!(fs::read(&kept)? == sibling_bytes);
    requests.extend(media());
    if row == 0 {
        assert_eq!(requests, [id, sibling_id]);
    } else {
        assert_eq!(requests, [sibling_id]);
    }

    daemon.call(Command::RestoreDeleted {
        account: ACCOUNT,
        name: "Dives".into(),
        remote: id,
    })?;
    wait("restored download published", || cancelled.try_exists())?;
    assert!(fs::read(cancelled)? == expected);
    assert!(fs::read(kept)? == sibling_bytes);
    Ok(())
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn leaving_issues_discards_an_inflight_plan_before_showing_files_again() -> io::Result<()> {
    let mut library = Library::new(364);
    let remote = library.folder(0, "Dives");
    library.file(remote, "reef.mkv", 32_768);
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    let local = lab.local("dives")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("Dives", &local, remote)?;
    wait("download receipt", || {
        let folders = daemon.call(Command::Snapshot)?.folders.unwrap();
        Ok(folders.pairs[0].state == Some(State::UpToDate))
    })?;
    fs::remove_file(local.join("reef.mkv"))?;
    let window = Window::open(&lab, None)?;
    window.title("Up to date")?;
    let (listed, release) = lab.cloud.hold_listing(remote);
    window.keys(&["Tab", "Tab", "Tab", "Return"])?;
    listed.recv_timeout(Duration::from_secs(5)).unwrap();
    window.title("Checking files")?;
    window.keys(&["shift+Tab", "Return"])?;
    window.title("Up to date")?;
    window.keys(&["Tab", "Return"])?;
    window.title("Checking files")?;
    let (again, resume) = lab.cloud.hold_listing(remote);
    drop(release);
    again.recv_timeout(Duration::from_secs(5)).unwrap();
    window.title("Checking files")?;
    drop(resume);
    window.title("Restore files")?;
    assert!(!local.join("reef.mkv").try_exists()?);
    window.quit()
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn issues_requires_a_fresh_click_to_restore_only_the_selected_nested_file() -> io::Result<()> {
    let mut library = Library::new(364);
    let remote = library.folder(0, "Dives");
    let nested = library.folder(remote, "Reef");
    let first = library.file(nested, "01.mkv", 32_768);
    let second = library.file(nested, "02.mkv", 16_384);
    let expected = library.bytes(second)?;
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    let local = lab.local("dives")?;
    let sibling = local.join("Reef/01.mkv");
    let selected = local.join("Reef/02.mkv");
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("Dives", &local, remote)?;
    let up_to_date = || {
        let folders = daemon.call(Command::Snapshot)?.folders.expect("folders");
        Ok(folders.pairs[0].state == Some(State::UpToDate))
    };
    wait("both nested downloads complete", up_to_date)?;
    fs::remove_file(&sibling)?;
    fs::remove_file(&selected)?;
    lab.cloud.take_requests();

    let window = Window::open(&lab, None)?;
    window.title("Up to date")?;
    window.keys(&["Tab", "Tab", "Tab", "Return"])?;
    window.title("Restore files")?;
    let restore_second = || {
        window.xdotool(&[
            "mousemove",
            "--window",
            &window.id,
            "522",
            "182",
            "click",
            "1",
        ])
    };

    // Another client replaces the plan after Desktop has rendered its buttons.
    let plan = daemon.plan("Dives")?;
    assert_eq!(plan.len(), 3, "{plan:?}");
    assert_eq!(plan[0].action, Action::DeletedInside);
    assert_eq!(plan[0].remote, Some(nested));
    for (item, id) in plan[1..].iter().zip([first, second]) {
        assert_eq!(item.action, Action::Deleted);
        assert_eq!(item.remote, Some(id));
    }
    // From Issues, tab past Pause and the first file to the second Restore.
    window.keys(&["Tab", "Tab", "Tab", "Return"])?;
    window.title("Review files again")?;
    window.keys(&["ctrl+comma"])?;
    window.title("Network")?;
    window.keys(&["Escape"])?;
    window.title("Review files again")?;
    assert!(!selected.try_exists()?);
    assert!(!sibling.try_exists()?);
    for request in lab.cloud.take_requests() {
        assert!(!request.contains("/download"), "{request}");
    }

    restore_second()?;
    wait("selected file restored", || selected.try_exists())?;
    wait("restore complete", up_to_date)?;
    window.title("Restore files")?;
    assert!(fs::read(selected)? == expected);
    assert!(!sibling.try_exists()?);
    let remaining = daemon.settled_plan("Dives")?;
    assert_eq!(remaining.len(), 2, "{remaining:?}");
    assert_eq!(remaining[0].action, Action::DeletedInside);
    assert_eq!(remaining[0].remote, Some(nested));
    assert_eq!(remaining[1].action, Action::Deleted);
    assert_eq!(remaining[1].remote, Some(first));
    window.quit()
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn reveal_selects_the_downloaded_file_or_opens_its_parent() -> io::Result<()> {
    let mut library = Library::new(364);
    let remote = library.folder(0, "Dives");
    let nested = library.folder(remote, "Reef #1");
    let file = library.file(nested, "coral #2.mkv", 32_768);
    let expected = library.bytes(file)?;
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    let local = lab.local("dives")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("Dives", &local, remote)?;
    wait("completed nested download", || {
        let folders = daemon.call(Command::Snapshot)?.folders.expect("folders");
        Ok(folders.pairs[0].state == Some(State::UpToDate))
    })?;
    assert!(fs::read(local.join("Reef #1/coral #2.mkv"))? == expected);
    let root = reqwest::Url::from_directory_path(&local).unwrap();
    let folder = format!("{root}Reef%20%231");
    let item = format!("['{folder}/coral%20%232.mkv']");

    for response in ["select", "fail", "stall"] {
        let home = tempfile::tempdir()?;
        let calls = home.path().join("calls");
        let done = home.path().join("done");
        let gdbus = home.path().join("gdbus");
        fs::write(
            &gdbus,
            r#"#!/bin/sh
printf '%s\n' "${0##*/}" "$@" >> "$HOME/calls"
if [ "${0##*/}" = gdbus ]; then
    case "$GDBUS_RESPONSE" in
        fail) exit 1 ;;
        stall) exec /bin/sleep 30 ;;
    esac
fi
: > "$HOME/done"
"#,
        )?;
        fs::set_permissions(&gdbus, fs::Permissions::from_mode(0o700))?;
        fs::hard_link(&gdbus, home.path().join("xdg-open"))?;
        let mut command = isolated(&activity(), home.path());
        command
            .env("SYNC_ACTIVITY_PROFILE", lab.profile())
            .env("PATH", home.path())
            .env("GDBUS_RESPONSE", response);
        let window = Window::launch(command, home)?;
        window.title("Up to date")?;
        assert!(!calls.try_exists()?);
        let started = Instant::now();
        window.keys(&["Tab", "Tab", "Tab", "Tab", "Tab", "Return"])?;
        wait("file manager request", || done.try_exists())?;
        if response == "stall" {
            // The helper has six seconds, plus one here for input and scheduling.
            assert!(started.elapsed() < Duration::from_secs(7));
        }
        let mut args = vec![
            "gdbus",
            "call",
            "--session",
            "--dest",
            "org.freedesktop.FileManager1",
            "--object-path",
            "/org/freedesktop/FileManager1",
            "--method",
            "org.freedesktop.FileManager1.ShowItems",
            &item,
            "",
        ];
        let folder_url = format!("{folder}/");
        if response != "select" {
            args.extend(["xdg-open", folder_url.as_str()]);
        }
        assert_eq!(fs::read_to_string(calls)?, args.join("\n") + "\n");
        window.quit()?;
    }
    Ok(())
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn desktop_starts_the_first_download_only_after_confirmation() -> io::Result<()> {
    let mut library = Library::new(364);
    let remote = library.folder(0, "Films");
    let file = library.file(remote, "dive.mkv", 1_000_000);
    let expected = library.bytes(file)?;
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    let local = lab.local("screenings")?;
    lab.cloud.hold();
    let daemon = lab.headless(&lab.cloud.token())?;
    let status = || -> io::Result<serde_json::Value> {
        let output = Process::new(env!("CARGO_BIN_EXE_lab-cli"))
            .env_clear()
            .arg("--profile")
            .arg(lab.profile())
            .args(["status", "--json"])
            .output()?;
        assert!(output.status.success(), "{output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(report["signed_in"], true);
        Ok(report)
    };
    let unpaired = || -> io::Result<()> {
        assert_eq!(status()?["folders"], serde_json::json!([]));
        assert!(fs::read_dir(&local)?.next().is_none());
        for request in lab.cloud.take_requests() {
            assert!(
                !request.contains("/download"),
                "download before confirmation"
            );
        }
        Ok(())
    };

    wait("first folder listing", || {
        Ok(daemon.call(Command::Snapshot)?.folders.is_some())
    })?;
    unpaired()?;
    let window = Window::open(&lab, Some(&local))?;
    window.title("Choose folders")?;
    window.keys(&["Tab", "Return"])?;
    window.title("Choose on put.io")?;
    window.keys(&["Tab", "Return"])?;
    window.title("Choose folders")?;
    unpaired()?;
    let click = || {
        window.xdotool(&[
            "mousemove",
            "--window",
            &window.id,
            "499",
            "357",
            "click",
            "1",
        ])
    };
    click()?;
    window.title("Confirm folders")?;
    unpaired()?;
    // Continue and Start Downloads overlap. Force a second click after the
    // preview arrives, while it could still be part of the first gesture.
    click()?;
    // Repeating Continue must never act as Start Downloads.
    window.keys(&["ctrl+Return"])?;
    let repeat = Instant::now();
    wait("confirmation after repeating Continue", || {
        assert_eq!(window.current_title()?, "put.io Sync · Confirm folders");
        unpaired()?;
        Ok(repeat.elapsed() >= Duration::from_millis(500))
    })?;
    // The listing changes after the user reads the size. The old token must fail.
    let extra = lab
        .cloud
        .library(|library| library.file(remote, "extra.srt", 512));
    window.keys(&["Tab", "Tab", "Return"])?;
    window.title("Choose folders")?;
    unpaired()?;
    lab.cloud.library(|library| library.remove(extra))?;
    window.keys(&["ctrl+Return"])?;
    window.title("Confirm folders")?;
    unpaired()?;
    window.keys(&["Tab", "Tab", "Return"])?;
    window.title("Downloading")?;
    wait("held media request", || {
        Ok(lab
            .cloud
            .take_requests()
            .iter()
            .any(|line| line.starts_with("GET https://s1.put.io/download/")))
    })?;

    let report = status()?;
    let folders = report["folders"].as_array().expect("CLI folders");
    assert_eq!(folders.len(), 1);
    let pair = &folders[0];
    assert_eq!(pair["remote_id"], remote);
    assert_eq!(pair["local"], local.to_str().unwrap());
    assert_eq!(pair["mode"], "download");
    assert_eq!(pair["state"], "downloading");
    assert!(!local.join("dive.mkv").exists());
    window.quit()?;
    let snapshot = daemon.call(Command::Snapshot)?.folders.expect("folders");
    assert_eq!(pair["name"], snapshot.pairs[0].name);
    assert_eq!(snapshot.pairs[0].state, Some(State::Downloading));
    lab.cloud.release();
    wait("download after quitting Desktop", || {
        let folders = daemon.call(Command::Snapshot)?.folders.expect("folders");
        Ok(folders.pairs[0].state == Some(State::UpToDate))
    })?;
    assert!(fs::read(local.join("dive.mkv"))? == expected);
    Ok(())
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn a_limit_change_keeps_choices_and_a_keyboard_preview_accepts_the_first_click() -> io::Result<()> {
    let mut library = Library::new(366);
    let remote = library.folder(0, "Films");
    let file = library.file(remote, "dive.mkv", 32_768);
    let expected = library.bytes(file)?;
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    let local = lab.local("screenings")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let window = Window::open(&lab, Some(&local))?;
    window.title("Choose folders")?;
    window.keys(&["Tab", "Return"])?;
    window.title("Choose on put.io")?;
    window.keys(&["Tab", "Return"])?;
    window.title("Choose folders")?;
    window.keys(&["ctrl+Return"])?;
    window.title("Confirm folders")?;
    let revision = daemon.call(Command::Snapshot)?.revision;
    daemon.call(Command::SetLimit { revision, kib: 512 })?;
    window.title("Choose folders")?;
    assert!(
        daemon
            .call(Command::Snapshot)?
            .folders
            .unwrap()
            .pairs
            .is_empty()
    );
    window.keys(&["ctrl+Return"])?;
    window.title("Confirm folders")?;
    window.xdotool(&[
        "mousemove",
        "--window",
        &window.id,
        "499",
        "357",
        "click",
        "1",
    ])?;
    wait("first click starts the selected download", || {
        local.join("dive.mkv").try_exists()
    })?;
    let snapshot = daemon.call(Command::Snapshot)?;
    assert_eq!(snapshot.download_limit_kib, 512);
    let folders = snapshot.folders.unwrap();
    assert_eq!(folders.pairs[0].remote, remote);
    assert_eq!(folders.pairs[0].local, local);
    assert!(fs::read(local.join("dive.mkv"))? == expected);
    window.quit()
}

#[test]
#[ignore = "requires xvfb-run, xdotool and SYNC_LAB_ACTIVITY pointing to the Rune activity executable"]
fn another_client_can_finish_setup_while_desktop_reviews_the_root() -> io::Result<()> {
    let mut library = Library::new(365);
    library.file(0, "at-root.mkv", 32_768);
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    let desktop = lab.local("desktop")?;
    let other = lab.local("other")?;
    lab.cloud.hold();
    let daemon = lab.headless(&lab.cloud.token())?;
    let window = Window::open(&lab, Some(&desktop))?;
    window.title("Choose folders")?;
    window.keys(&["Tab", "Return"])?;
    window.title("Choose on put.io")?;
    window.keys(&["Tab", "Return"])?;
    window.title("Choose folders")?;
    window.keys(&["ctrl+Return"])?;
    window.title("Confirm folders")?;
    assert!(
        daemon
            .call(Command::Snapshot)?
            .folders
            .unwrap()
            .pairs
            .is_empty()
    );
    daemon.pair("root", &other, 0)?;
    window.title("Downloading")?;
    window.quit()?;
    lab.cloud.release();
    wait("the other destination receives the file", || {
        Ok(other.join("at-root.mkv").exists())
    })?;
    assert!(fs::read_dir(desktop)?.next().is_none());
    Ok(())
}
