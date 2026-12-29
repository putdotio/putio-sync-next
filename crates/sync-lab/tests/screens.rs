#![cfg(any(target_os = "macos", target_os = "linux"))]

use serde_json::{Value, json};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::time::{Duration, Instant};
use std::{fs, io, thread};
use sync_client::{Command, SOCKET, call, respond};
use sync_lab::installed::{Answer, IDLE, Installed, OFF, answer, done, off};
use sync_lab::{ACCOUNT, Daemon, Fault, Lab, Library, Link};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const CLI: &str = env!("CARGO_BIN_EXE_lab-cli");
const LOGIN: &str = "Not signed in. Run \"putio-sync login\".\n";
const LOOKS: &str = "Sync still looks for changes, so this list is not complete yet.";
const SIGNED_IN: &str = "Signed in as altay.\n";

fn cli(profile: &Path, args: &[&str]) -> io::Result<Answer> {
    let mut command = Process::new(CLI);
    let command = command.arg("--profile").arg(profile).args(args).env_clear();
    let command = command.stdin(Stdio::null()).stdout(Stdio::piped());
    answer(command.stderr(Stdio::piped()).spawn()?)
}

fn failed(err: &str) -> Answer {
    Answer {
        code: Some(1),
        out: String::new(),
        err: err.into(),
    }
}

fn parsed(answer: &Answer) -> Value {
    assert_eq!(answer.err, "");
    assert_eq!(answer.out.matches("\n}").count(), 1, "{}", answer.out);
    assert!(answer.out.ends_with("}\n"), "{}", answer.out);
    serde_json::from_str(&answer.out).expect("one document")
}

struct Case {
    lab: Lab,
    local: PathBuf,
    remote: u64,
}

impl Case {
    fn new(fill: impl FnOnce(&mut Library, u64)) -> io::Result<Self> {
        let mut library = Library::new(23);
        let remote = library.folder(0, "Films");
        fill(&mut library, remote);
        let mut lab = Lab::new(DAEMON, library)?;
        lab.downloads = Some((2, Duration::from_secs(3600)));
        lab.cloud.set_name("altay");
        let local = lab.local("films")?;
        Ok(Self { lab, local, remote })
    }

    fn start(&self) -> io::Result<Daemon> {
        self.lab.headless(&self.lab.cloud.token())
    }

    fn pair(&self) -> io::Result<Daemon> {
        let daemon = self.start()?;
        daemon.pair("films", &self.local, self.remote)?;
        Ok(daemon)
    }

    fn cli(&self, args: &[&str]) -> io::Result<Answer> {
        cli(&self.lab.profile(), args)
    }

    fn json(&self, command: &str) -> io::Result<Value> {
        let answer = self.cli(&[command, "--json"])?;
        assert_eq!(answer.code, Some(0), "{answer:?}");
        Ok(parsed(&answer))
    }

    /// Wait until `command` prints exactly this.
    fn prints(&self, command: &[&str], text: &str) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let now = self.cli(command)?;
            if now == done(text) {
                return Ok(());
            }
            assert!(Instant::now() < deadline, "{now:?}, not {text:?}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn status(&self, text: &str) -> io::Result<()> {
        self.prints(&["status"], text)
    }

    /// Run a command exactly as a text prints it.
    fn follow(&self, text: &str, command: &str) -> io::Result<Answer> {
        let mut quoted = text.split("\"putio-sync ").skip(1);
        let mut quoted = quoted.by_ref().filter_map(|rest| rest.split('"').next());
        let found = quoted.find(|found| found.starts_with(command));
        let found = found.unwrap_or_else(|| panic!("no {command} in {text}"));
        self.cli(&found.split(' ').collect::<Vec<_>>())
    }
}

fn up_to_date(files: &str) -> String {
    format!("films   {files}, up to date\n{SIGNED_IN}")
}

#[test]
fn questions_never_start_sync_and_say_why_it_does_not_run() -> io::Result<()> {
    let sync = Installed::new(CLI, DAEMON, Library::new(1))?;
    let asks = |text: &str, state: &str| -> io::Result<()> {
        for command in ["status", "problems"] {
            assert_eq!(sync.cli(&[command])?, off(text));
            for args in [[command, "--json"], ["--json", command]] {
                let answer = sync.cli(&args)?;
                assert_eq!(answer.code, Some(3));
                let mut wanted = json!({
                    "format": 1, "sync": state, "message": text.trim_end(), "problems": null
                });
                if command == "status" {
                    for field in ["signed_in", "user", "folders", "download_limit_kib"] {
                        wanted[field] = Value::Null;
                    }
                }
                assert_eq!(parsed(&answer), wanted);
            }
        }
        assert!(sync.services()?.is_empty());
        Ok(())
    };
    asks(IDLE, "not_running")?;
    assert!(!sync.profile().exists());
    sync.start()?;
    sync.stop()?;
    asks(OFF, "stopped")?;
    let wrong = sync.cli(&["plan", "films", "--json"])?;
    assert_eq!((wrong.code, &*wrong.out), (Some(2), ""));
    Ok(())
}

#[test]
fn status_json_distinguishes_inheritance_from_a_capped_override() -> io::Result<()> {
    let case = Case::new(|_, _| {})?;
    let daemon = case.pair()?;
    let mut revision = daemon.call(Command::Snapshot)?.revision;
    for (shared, folder, effective) in [
        (512, Some(1024), 512),
        (2048, Some(1024), 1024),
        (2048, None, 2048),
        (256, None, 256),
    ] {
        let current = daemon.call(Command::Snapshot)?;
        if current.download_limit_kib != shared {
            revision = daemon
                .call(Command::SetLimit {
                    revision,
                    kib: shared,
                })?
                .revision;
        }
        if current.folders.unwrap().pairs[0].download_limit_kib != folder {
            revision = daemon
                .call(Command::SetFolderLimit {
                    account: ACCOUNT,
                    revision,
                    name: "films".into(),
                    kib: folder,
                })?
                .revision;
        }
        let status = case.json("status")?;
        let pair = &status["folders"][0];
        assert_eq!(status["download_limit_kib"], shared);
        assert_eq!(pair.get("download_limit_kib"), Some(&json!(folder)));
        assert_eq!(pair["effective_download_limit_kib"], effective);
    }
    Ok(())
}

#[test]
fn each_state_has_its_line_and_its_word() -> io::Result<()> {
    let case = Case::new(|library, remote| {
        for at in 0..3 {
            library.file(remote, format!("{at}.mkv"), 50_000);
        }
    })?;
    let out = case.lab.daemon()?;
    assert_eq!(case.cli(&["status"])?, done(LOGIN));
    let status = case.json("status")?;
    assert_eq!(status["signed_in"], false);
    assert_eq!(status.get("download_limit_kib"), Some(&Value::Null));
    assert_eq!(status["message"], LOGIN.trim_end());
    assert!(status["folders"].is_null() && status["user"].is_null());
    for args in [&["problems"][..], &["problems", "--json"]] {
        assert_eq!(case.cli(args)?, failed(LOGIN));
    }
    out.kill()?;

    let daemon = case.start()?;
    // Sync asks for the name with the first download check.
    case.status(
        "No folders yet. Add one, for example: putio-sync add /Movies ~/Movies\nSigned in.\n",
    )?;
    assert_eq!(case.json("status")?["folders"], json!([]));
    assert_eq!(
        case.cli(&["folders", "retry", "films"])?,
        failed("There is no folder named films.\n")
    );
    case.lab.cloud.hold();
    daemon.pair("films", &case.local, case.remote)?;
    case.status(&format!("films   0 of 3 files, 2 downloading\n{SIGNED_IN}"))?;
    let status = case.json("status")?;
    let folder = &status["folders"][0];
    assert_eq!(folder["state"], "downloading");
    assert_eq!(folder["downloading_bytes"]["total"], 100_000);
    let files = json!({"total": 3, "here": 0, "checking": 0, "downloading": 2, "waiting": 1,
        "held_back": 0, "deleted_here": 0});
    assert_eq!(folder["files"], files);
    case.lab.cloud.release();
    case.status(&up_to_date("3 files"))?;
    assert_eq!(case.cli(&["problems"])?, done("No problems.\n"));
    assert_eq!(
        case.json("problems")?,
        json!({"format": 1, "sync": "running", "message": null, "problems": []})
    );
    let files = json!({"total": 3, "here": 3, "checking": 0, "downloading": 0, "waiting": 0,
        "held_back": 0, "deleted_here": 0});
    assert_eq!(
        case.json("status")?,
        json!({"format": 1, "sync": "running", "message": null, "signed_in": true,
            "download_limit_kib": 1048576,
            "user": "altay", "problems": 0, "folders": [{
                "download_limit_kib": null, "effective_download_limit_kib": 1048576,
                "name": "films", "local": case.local, "remote": "/Films",
                "remote_id": case.remote, "mode": "download", "state": "up_to_date",
                "files": files, "downloading_bytes": null, "problems": 0}]})
    );

    let paused = case.cli(&["folders", "pause", "films"])?;
    assert_eq!(paused, done("films is paused.\n"));
    let text = format!("films   Paused. Run \"putio-sync folders resume films\".\n{SIGNED_IN}");
    case.status(&text)?;
    let resumed = case.follow(&text, "folders resume")?;
    assert_eq!(resumed, done("films is on again.\n"));
    case.status(&up_to_date("3 files"))?;
    assert_eq!(
        case.cli(&["folders", "pause", "Moveis"])?,
        failed("There is no folder named Moveis. Your folders: films.\n")
    );

    for mode in [0o000, 0o555] {
        fs::set_permissions(&case.local, fs::Permissions::from_mode(mode))?;
        let seen = case.cli(&["status"]);
        fs::set_permissions(&case.local, fs::Permissions::from_mode(0o755))?;
        let line = "films   Not available. Run \"putio-sync problems\".\n";
        assert!(seen?.out.starts_with(line), "{mode:o}");
    }

    let away = case.local.with_file_name("away");
    fs::rename(&case.local, &away)?;
    case.cli(&["folders", "retry", "films"])?;
    let status = format!(
        "films   Not available. Run \"putio-sync problems\".\nProblems: 1. Run \"putio-sync problems\".\n{SIGNED_IN}"
    );
    case.status(&status)?;
    let found = case.follow(&status, "problems")?.out;
    let text = format!(
        "films: 0 files\n  Sync cannot find the folder that it knows at {}. Reconnect its drive, or put the original folder back.\n  Sync tries again ",
        case.local.display()
    );
    assert!(found.starts_with(&text.replace(": 0 files", "")), "{found}");
    assert!(found.ends_with(".\n\n1 problem.\n"), "{found}");
    fs::rename(&away, &case.local)?;
    case.cli(&["folders", "retry", "films"])?;
    case.status(&up_to_date("3 files"))?;

    case.lab.cloud.library(|library| {
        for at in 0..3 {
            library.file(case.remote, format!("new {at}.mkv"), 1_000);
        }
    });
    case.lab.cloud.limit_media(Some(600));
    case.cli(&["folders", "retry", "films"])?;
    case.status(&format!(
        "films   3 of 6 files, 3 waiting\nProblems: 1. Run \"putio-sync problems\".\n{SIGNED_IN}"
    ))?;
    assert_eq!(
        case.cli(&["problems"])?,
        done(
            "All folders: 3 files\n  Downloads wait. put.io asked for a pause of 10 min.\n  Sync tries again in 10 min.\n\n1 problem.\n"
        )
    );
    let found = case.json("problems")?["problems"][0].clone();
    assert_eq!(
        (&found["folder"], &found["files"]),
        (&Value::Null, &json!(3))
    );
    assert!(found["retry_at"].is_u64(), "{found}");
    Ok(())
}

#[test]
fn an_advice_works_exactly_as_it_is_printed() -> io::Result<()> {
    let mut film = 0;
    let case = Case::new(|library, remote| {
        film = library.file(remote, "a.mkv", 1_000);
        library.file(remote, "bad.mkv", 1_000);
    })?;
    case.lab.cloud.damage_file(Some("bad.mkv"));
    let daemon = case.pair()?;
    let held = format!(
        "films   1 of 2 files, 1 held back\nProblems: 1. Run \"putio-sync problems\".\n{SIGNED_IN}"
    );
    case.status(&held)?;
    let text = case.cli(&["problems"])?.out;
    assert!(
        text.starts_with("films: bad.mkv\n  bad.mkv did not arrive after three attempts. ")
            && text.ends_with("\n  Sync waits for you.\n\n1 problem.\n"),
        "{text}"
    );
    case.lab.cloud.damage_file(None);
    assert_eq!(
        case.follow(&text, "folders retry")?,
        done("Sync tries the failed downloads of films again.\n")
    );
    case.status(&up_to_date("2 files"))?;

    let path = case.local.join("a.mkv");
    fs::write(&path, "mine")?;
    case.cli(&["folders", "retry", "films"])?;
    case.status(&held)?;
    let text = case.cli(&["problems"])?.out;
    assert!(text.contains("rename or move your copy"), "{text}");
    fs::rename(&path, case.local.join("own.mkv"))?;
    let plan = format!(
        "No changes for films.\n\nDeleted here, kept on put.io:\n{film:>10}   a.mkv\nTo download one again: putio-sync folders restore films ID\n"
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    while case.follow(&text, "plan")? != done(&plan) {
        assert!(
            Instant::now() < deadline,
            "{:?}",
            case.follow(&text, "plan")
        );
    }
    assert_eq!(
        case.follow(&text, "folders restore")?,
        done("Sync downloads it again.\n")
    );
    case.status(&up_to_date("2 files"))?;
    let wanted = case.lab.cloud.library(|library| library.bytes(film))?;
    assert!(fs::read(&path)? == wanted);

    let link = case.local.with_file_name("link");
    fs::hard_link(&path, &link)?;
    case.lab
        .cloud
        .library(|library| library.rename(film, "z.mkv"))?;
    case.cli(&["folders", "retry", "films"])?;
    case.status(&held)?;
    let text = case.cli(&["problems"])?.out;
    let advice = "Sync cannot move a.mkv to z.mkv, because the file has a second name (hard link) on this drive. Delete the other name.\n";
    assert!(text.contains(advice), "{text}");
    fs::remove_file(link)?;
    case.cli(&["folders", "retry", "films"])?;
    case.status(&up_to_date("2 files"))?;
    assert!(case.local.join("z.mkv").exists() && !path.exists());

    let show = case.local.join("Show");
    let episode = case.lab.cloud.library(|library| {
        let show = library.folder(case.remote, "Show");
        library.file(show, "e.mkv", 1_000)
    });
    case.cli(&["folders", "retry", "films"])?;
    case.status(&up_to_date("3 files"))?;
    fs::set_permissions(&show, fs::Permissions::from_mode(0o000))?;
    case.lab
        .cloud
        .library(|library| library.rewrite(episode, 2_000))?;
    case.cli(&["folders", "retry", "films"])?;
    let deadline = Instant::now() + Duration::from_secs(60);
    let closed = "films: Show\n  Sync cannot open the folder Show here, so it cannot compare any folder of films. Restore access to it.\n";
    while !case.cli(&["problems"])?.out.starts_with(closed) {
        assert!(Instant::now() < deadline, "{:?}", case.cli(&["problems"]));
    }
    fs::set_permissions(&show, fs::Permissions::from_mode(0o755))?;
    case.cli(&["folders", "retry", "films"])?;
    case.status(&up_to_date("3 files"))?;
    assert_eq!(fs::metadata(show.join("e.mkv"))?.len(), 2_000);

    fs::set_permissions(&case.local, fs::Permissions::from_mode(0o000))?;
    case.cli(&["folders", "retry", "films"])?;
    let deadline = Instant::now() + Duration::from_secs(60);
    let closed = format!(
        "films\n  Sync cannot open {}. Restore access to it.\n",
        case.local.display()
    );
    while !case.cli(&["problems"])?.out.starts_with(&closed) {
        assert!(Instant::now() < deadline, "{:?}", case.cli(&["problems"]));
    }
    fs::set_permissions(&case.local, fs::Permissions::from_mode(0o755))?;
    drop(daemon);
    Ok(())
}

#[test]
fn a_list_that_another_client_ends_is_read_again_in_full() -> io::Result<()> {
    const COUNT: usize = 1_500;
    let name = |at: usize| format!("{at:04} {}.mkv", "long name ".repeat(15));
    let case = Case::new(|library, remote| {
        for at in 0..COUNT {
            library.file(remote, name(at), 1_000);
        }
    })?;
    for at in 0..COUNT {
        fs::write(case.local.join(name(at)), b"mine")?;
    }
    let _daemon = case.pair()?;
    case.status(&format!(
        "films   0 of 1,500 files, 1,500 held back\nProblems: 1,500. Run \"putio-sync problems\".\n{SIGNED_IN}"
    ))?;
    let home = tempfile::TempDir::new_in("/tmp")?;
    let between = home.path().join("p");
    fs::DirBuilder::new().mode(0o700).create(&between)?;
    let listener = UnixListener::bind(between.join(SOCKET))?;
    let real = case.lab.profile();
    let (ends, ended) = std::sync::mpsc::channel();
    // Ends the list before the second page, for as many times as the test wants.
    thread::spawn(move || {
        let mut left = 0;
        for stream in listener.incoming().flatten() {
            left += ended.try_iter().sum::<usize>();
            let _ = respond(stream, |command| {
                if matches!(command, Command::More { .. }) && left > 0 {
                    left -= 1;
                    let account = ACCOUNT;
                    call(&real, Command::Problems { account })
                        .map_err(|error| error.to_string())?;
                }
                call(&real, command).map_err(|error| error.to_string())
            });
        }
    });
    for times in [0, 1, 2] {
        ends.send(times).expect("the client between");
        let text = cli(&between, &["problems"])?;
        assert_eq!(
            (text.code, &*text.err),
            (Some(0), ""),
            "ended {times} times"
        );
        assert!(text.out.ends_with("\n\n1,500 problems.\n"));
        let mut seen: Vec<_> = text
            .out
            .lines()
            .filter(|line| line.starts_with("films: "))
            .collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), COUNT, "ended {times} times");
    }
    ends.send(3).expect("the client between");
    assert_eq!(
        cli(&between, &["problems", "--json"])?,
        failed("This list expired. Run the command again.\n")
    );
    Ok(())
}

#[test]
fn a_name_cannot_forge_a_line_and_json_keeps_it_exactly() -> io::Result<()> {
    let evil = "x\u{202e}\u{2066} é.mkv";
    let shown = r"x\u{202e}\u{2066} é.mkv";
    let case = Case::new(|library, remote| {
        library.file(remote, evil, 1_000);
    })?;
    fs::write(case.local.join(evil), "mine")?;
    case.lab.cloud.set_name("al\ntay\u{202e}");
    let _daemon = case.pair()?;
    let status = "films   0 of 1 file, 1 held back\nProblems: 1. Run \"putio-sync problems\".\nSigned in as al\\ntay\\u{202e}.\n";
    case.status(status)?;
    assert_eq!(
        case.cli(&["problems"])?,
        done(&format!(
            "films: {shown}\n  Another item here has the name {shown}, so Sync did not download the file from put.io. Rename or move that item.\n  Sync waits for you.\n\n1 problem.\n"
        ))
    );
    for command in ["problems", "status"] {
        let raw = case.cli(&[command, "--json"])?.out;
        let hidden = |c: char| c != '\n' && (c.is_control() || !matches!(c, ' '..='~' | 'é'));
        assert!(!raw.contains(hidden), "{raw:?}");
    }
    assert_eq!(case.json("problems")?["problems"][0]["path"], evil);
    let status = case.json("status")?;
    assert_eq!(status["user"], "al\ntay\u{202e}");
    Ok(())
}

#[test]
fn a_notice_of_sync_is_never_hidden() -> io::Result<()> {
    let case = Case::new(|library, remote| {
        library.file(remote, "a.mkv", 1_000);
        library.file(remote, "b.mkv", 1_000);
    })?;
    let daemon = case.pair()?;
    case.status(&up_to_date("2 files"))?;
    let config = case.lab.profile().join("config.toml");
    let good = fs::read(&config)?;
    let notice =
        "Sync cannot use config.toml and keeps the old settings. Line 1: this is not valid TOML.";
    fs::write(&config, "broken")?;
    let shown = format!("films   2 files, up to date\n{notice}\n{SIGNED_IN}");
    case.status(&shown)?;
    assert_eq!(case.json("status")?["message"], notice);
    assert_eq!(case.cli(&["problems"])?, done(&format!("{notice}\n")));
    assert_eq!(case.json("problems")?["message"], notice);

    fs::write(&config, &good)?;
    fs::write(case.local.join("a.mkv"), "mine")?;
    case.cli(&["folders", "retry", "films"])?;
    let held = "films   1 of 2 files, 1 held back\nProblems: 1. Run \"putio-sync problems\".\n";
    case.status(&format!("{held}{SIGNED_IN}"))?;
    fs::write(&config, "broken")?;
    case.status(&format!("{held}{notice}\n{SIGNED_IN}"))?;
    let list = case.cli(&["problems"])?.out;
    let end = format!("\n\n1 problem.\n{notice}\n");
    assert!(list.ends_with(&end), "{list}");

    drop(daemon);
    case.lab.cloud.set_link(Link {
        delay: Duration::from_secs(2),
        ..Link::default()
    });
    let daemon = case.start()?;
    let shown = format!("films   Looking for changes\n{notice}\nSigned in.\n");
    case.status(&shown)?;
    let both = format!("{notice} {LOOKS}");
    assert_eq!(case.cli(&["problems"])?, done(&format!("{both}\n")));
    drop(daemon);
    let _daemon = case.start()?;
    case.status(&shown)?;
    assert_eq!(case.json("problems")?["message"], json!(both));
    Ok(())
}

#[test]
fn no_problems_is_only_said_after_the_first_comparison() -> io::Result<()> {
    let case = Case::new(|library, remote| {
        library.file(remote, "a.mkv", 1_000);
    })?;
    drop(case.pair()?);
    case.lab.cloud.set_link(Link {
        delay: Duration::from_millis(100),
        ..Link::default()
    });
    let first = |args: &[&str]| -> io::Result<(Daemon, Answer)> {
        let daemon = case.start()?;
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let seen = case.cli(args)?;
            if seen.code == Some(0) {
                return Ok((daemon, seen));
            }
            assert!(Instant::now() < deadline, "{seen:?}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    let (daemon, text) = first(&["problems"])?;
    assert_eq!(text, done(&format!("{LOOKS}\n")));
    drop(daemon);
    let (_daemon, json) = first(&["problems", "--json"])?;
    let json = parsed(&json);
    assert_eq!(
        (&json["message"], &json["problems"]),
        (&json!(LOOKS), &json!([]))
    );
    case.prints(&["problems"], "No problems.\n")?;
    assert_eq!(case.json("problems")?["message"], Value::Null);
    Ok(())
}

#[test]
fn a_service_that_ends_before_the_list_gives_the_usual_answer() -> io::Result<()> {
    let case = Case::new(|_, _| ())?;
    let _daemon = case.pair()?;
    case.status(&format!("films   No files, up to date\n{SIGNED_IN}"))?;
    let home = tempfile::TempDir::new_in("/tmp")?;
    let between = home.path().join("p");
    let path = between.to_string_lossy();
    let sync = Installed::new(CLI, DAEMON, Library::new(1))?;
    fs::DirBuilder::new().mode(0o700).create(&between)?;
    for json in [false, true] {
        let socket = between.join(SOCKET);
        let listener = UnixListener::bind(&socket)?;
        let real = case.lab.profile();
        let ends = thread::spawn(move || {
            let (stream, _) = listener.accept()?;
            respond(stream, |command| {
                fs::remove_file(&socket).map_err(|error| error.to_string())?;
                call(&real, command).map_err(|error| error.to_string())
            })
        });
        let args = ["problems", "--json"];
        let mut all = vec!["--profile", &path];
        all.extend(&args[..1 + usize::from(json)]);
        let seen = sync.cli(&all)?;
        ends.join().expect("the service")?;
        assert_eq!(seen.code, Some(3), "{seen:?}");
        match json {
            true => assert_eq!(parsed(&seen)["sync"], "not_running"),
            false => assert_eq!(seen, off(IDLE)),
        }
    }
    Ok(())
}

#[test]
fn a_long_api_limit_is_one_problem_with_its_real_end() -> io::Result<()> {
    let case = Case::new(|library, remote| {
        library.file(remote, "a.mkv", 1_000);
    })?;
    let _daemon = case.pair()?;
    case.status(&up_to_date("1 file"))?;
    case.lab.cloud.fail(0, Fault::Limited(600));
    case.cli(&["folders", "retry", "films"])?;
    case.prints(
        &["problems"],
        "All folders\n  Downloads wait. put.io asked for a pause of 10 min.\n  Sync tries again in 10 min.\n\n1 problem.\n",
    )?;
    let status = case.cli(&["status"])?.out;
    let end = format!("\nProblems: 1. Run \"putio-sync problems\".\n{SIGNED_IN}");
    assert!(status.ends_with(&end), "{status}");
    assert_eq!(status.lines().count(), 3, "{status}");
    Ok(())
}

#[test]
fn a_list_during_a_plan_has_the_message_of_the_list() -> io::Result<()> {
    let case = Case::new(|library, remote| {
        library.file(remote, "a.mkv", 1_000);
    })?;
    let _daemon = case.pair()?;
    case.status(&up_to_date("1 file"))?;
    case.lab.cloud.set_link(Link {
        delay: Duration::from_millis(400),
        ..Link::default()
    });
    let busy = "Another command is running. This is the last known state.";
    for json in [false, true] {
        thread::scope(|scope| {
            let plan = scope.spawn(|| case.cli(&["plan", "films"]));
            case.status(&format!("films   1 file, up to date\n{busy}\n{SIGNED_IN}"))?;
            if json {
                let list = case.json("problems")?;
                assert_eq!(
                    (&list["message"], &list["problems"]),
                    (&Value::Null, &json!([]))
                );
            } else {
                assert_eq!(case.cli(&["problems"])?, done("No problems.\n"));
            }
            let plan = plan.join().expect("a plan")?;
            assert_eq!(plan, done("No changes for films.\n"));
            Ok::<_, io::Error>(())
        })?;
    }
    Ok(())
}

#[test]
fn a_failed_plan_hides_no_folder() -> io::Result<()> {
    let case = Case::new(|library, remote| {
        library.file(remote, "a.mkv", 1_000);
    })?;
    let _daemon = case.pair()?;
    case.status(&up_to_date("1 file"))?;
    for fault in [Fault::NoPage, Fault::Unavailable] {
        case.lab.cloud.fail_call(1, fault);
        assert_eq!(case.cli(&["plan", "films"])?.code, Some(1));
        assert_eq!(case.cli(&["status"])?, done(&up_to_date("1 file")));
        assert_eq!(case.cli(&["problems"])?, done("No problems.\n"));
    }
    Ok(())
}

#[test]
fn broken_settings_are_named_by_every_command_that_writes_them() -> io::Result<()> {
    let case = Case::new(|library, remote| {
        library.file(remote, "a.mkv", 1_000);
    })?;
    let daemon = case.pair()?;
    case.status(&up_to_date("1 file"))?;
    let notice =
        "Sync cannot use config.toml and keeps the old settings. Line 1: this is not valid TOML.";
    fs::write(case.lab.profile().join("config.toml"), "broken")?;
    for args in [&["remove", "films", "--yes"][..], &["set-limit", "5", "2"]] {
        assert_eq!(case.cli(args)?, failed(&format!("{notice}\n")), "{args:?}");
    }
    daemon.call(Command::Logout)?;
    let seen = case.json("status")?;
    let message = seen["message"].as_str().expect("a message");
    let why = message.strip_prefix(notice).expect("the notice first");
    assert!(why.starts_with(" Not signed in."), "{message}");
    assert_eq!(why.matches("Not signed in").count(), 1);
    assert_eq!(case.cli(&["status"])?, done(&format!("{message}\n")));
    assert_eq!(case.cli(&["problems"])?, failed(&format!("{message}\n")));
    Ok(())
}
