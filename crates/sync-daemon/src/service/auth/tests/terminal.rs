use super::*;
use nix::pty::openpty;
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use sync_core::profile::Profile;

struct Daemon(Child);

impl Daemon {
    fn wait_for_ipc(&mut self, path: &Path) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match sync_client::call(path, sync_client::Command::Snapshot) {
                Ok(_) => return Ok(()),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) && Instant::now() < deadline
                        && self.0.try_wait()?.is_none() =>
                {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn isolated_owner() -> io::Result<()> {
    let Some(addr) = std::env::var_os("SYNC_TEST_TLS_SOCKET") else {
        return Ok(());
    };
    let profile = Path::new(".");
    sync_client::check_profile(profile)?;
    let transport = Https::loopback(
        addr.to_str().unwrap().parse().unwrap(),
        &fs::read("../ca.der")?,
    );
    let state = Profile::open(profile)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let owner = if std::env::var_os("SYNC_TEST_HEADLESS").is_some() {
        runtime.block_on(Owner::headless(io::stdin().lock(), transport))?
    } else {
        Owner::new(Auth::new(transport, Some(Box::new(Memory::default()))))
    };
    crate::service::serve(profile, state, owner, runtime)
}

fn isolated(path: &Path, profile: &Path) -> Command {
    let mut cmd = Command::new(path);
    cmd.current_dir(profile)
        .env_clear()
        .env("HOME", profile)
        .stdin(Stdio::null());
    cmd
}

fn configured(base: &Path, pairs: &[(&str, u64)]) -> io::Result<std::path::PathBuf> {
    let path = base.join("p");
    fs::create_dir(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    let mut config = "download_limit_kib = 1\n".to_owned();
    fs::write(path.join("config.toml"), &config)?;
    for (name, id) in pairs {
        let local = base.join(name);
        fs::create_dir(&local)?;
        config.push_str(&format!(
            "[folders.7.pairs.{name}]\nlocal = {local:?}\nremote = {id}\nmode = 'download'\n"
        ));
    }
    let mut profile = Profile::open(&path)?;
    let catalog = crate::service::folders::fixture()?;
    let token = profile.preview(&catalog, 1, config)?.token.clone();
    profile.apply(&catalog, &token, |_| Ok(()))?;
    Ok(path)
}

fn spawn_headless(path: &Path, api: &Server, input: &[u8]) -> io::Result<Daemon> {
    fs::write(path.join("../ca.der"), &api.certificate)?;
    let mut child = Daemon(
        isolated(&std::env::current_exe()?, path)
            .args(["--exact", "service::auth::tests::terminal::isolated_owner"])
            .env("SYNC_TEST_TLS_SOCKET", api.addr.to_string())
            .env("SYNC_TEST_HEADLESS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    child.0.stdin.take().unwrap().write_all(input)?;
    Ok(child)
}

fn start_headless(path: &Path, api: &Server) -> io::Result<Daemon> {
    let mut child = spawn_headless(path, api, TOKEN.as_bytes())?;
    child.wait_for_ipc(path)?;
    Ok(child)
}

fn settled(path: &Path) -> io::Result<sync_client::Snapshot> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let status = sync_client::call(path, sync_client::Command::Snapshot)?;
        if status.warning.as_deref() != Some("Verifying remote folders.") {
            return Ok(status);
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn stalled_scan_serves_status_before_timeout_and_recovers_on_request() -> io::Result<()> {
    use sync_client::{Command, call};
    let dir = tempfile::tempdir()?;
    let path = configured(&dir.path().canonicalize()?, &[("films", 1)])?;
    let api = Server::new([
        ok(VALIDATE, USER),
        ok(VALIDATE, USER),
        Reply {
            route: FILMS.into(),
            raw: String::new(),
        },
        ok(VALIDATE, USER),
        films(0),
        root(),
        ok(VALIDATE, USER),
    ]);
    let daemon = start_headless(&path, &api)?;
    api.stalled.recv_timeout(Duration::from_secs(5)).unwrap();
    let pending = call(&path, Command::Snapshot)?;
    assert_eq!(
        pending.warning.as_deref(),
        Some("Verifying remote folders.")
    );
    assert_eq!(pending.account, Some(7));
    assert!(pending.folders.is_none());
    assert!(call(&path, Command::Folders).is_err());
    let failed = settled(&path)?;
    assert!(failed.folders.is_none() && failed.warning.is_some());
    assert_eq!(failed.account, Some(7));
    let recovered = call(&path, Command::Folders)?;
    assert!(recovered.warning.is_none());
    assert!(recovered.folders.unwrap().pairs[0].unavailable.is_none());
    drop(daemon);
    api.done();
    Ok(())
}

#[test]
fn logout_cancels_in_flight_startup_without_followup_requests() -> io::Result<()> {
    use sync_client::{Command, call};
    let dir = tempfile::tempdir()?;
    let path = configured(&dir.path().canonicalize()?, &[("films", 1)])?;
    let api = Server::new([
        ok(VALIDATE, USER),
        ok(VALIDATE, USER),
        Reply {
            route: FILMS.into(),
            raw: String::new(),
        },
    ]);
    let daemon = start_headless(&path, &api)?;
    api.stalled.recv_timeout(Duration::from_secs(5)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    assert_eq!(call(&path, Command::Logout)?.account, None);
    let status = call(&path, Command::Snapshot)?;
    assert!(status.account.is_none() && status.folders.is_none() && status.warning.is_none());
    assert!(call(&path, Command::Folders).is_err());
    assert!(Instant::now() < deadline);
    drop(daemon);
    api.done();
    Ok(())
}

#[test]
fn cold_start_scan_failure_keeps_ipc_and_pauses_folders() -> io::Result<()> {
    use sync_client::{Command, call};
    for failure in [
        reply(FILMS, 503, TOKEN),
        limited(FILMS, 429),
        limited(FILMS, 503),
        Reply {
            route: FILMS.into(),
            raw: "HTTP/1.1 429 Busy\r\nRetry-After: 600\r\nContent-Length: 99\r\nConnection: close\r\n\r\n".into(),
        },
        ok(FILMS, r#"{"status":"OK","file":{}}"#),
    ] {
        let dir = tempfile::tempdir()?;
        let path = configured(&dir.path().canonicalize()?, &[("films", 1)])?;
        let limited = failure.raw.contains("Retry-After");
        let api = Server::new([ok(VALIDATE, USER), ok(VALIDATE, USER), failure]);
        let daemon = start_headless(&path, &api)?;
        for _ in 0..4 {
            let status = settled(&path)?;
            assert_eq!(status.account, Some(7));
            assert!(status.folders.is_none());
            assert_eq!(status.revision, 2);
            let warning = status.warning.unwrap();
            assert!(!warning.contains(TOKEN));
            if limited {
                assert!(
                    call(&path, Command::Folders)
                        .unwrap_err()
                        .to_string()
                        .contains("Rate limited")
                );
            }
        }
        call(&path, Command::Logout)?;
        assert_eq!(call(&path, Command::Snapshot)?.account, None);
        drop(daemon);
        api.done();
    }
    Ok(())
}

#[test]
fn malformed_stdin_never_validates_and_failed_validation_never_scans() -> io::Result<()> {
    use sync_client::{Command, call};
    let dir = tempfile::tempdir()?;
    let path = configured(&dir.path().canonicalize()?, &[("films", 1)])?;
    let api = Server::new([]);
    let mut bad = spawn_headless(&path, &api, b"two\nlines")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while bad.0.try_wait()?.is_none() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!bad.0.wait()?.success());
    assert!(!path.join(sync_client::SOCKET).exists());
    api.done();
    for response in [
        reply(VALIDATE, 401, TOKEN),
        reply(VALIDATE, 503, TOKEN),
        limited(VALIDATE, 429),
    ] {
        let dir = tempfile::tempdir()?;
        let path = configured(&dir.path().canonicalize()?, &[("films", 1)])?;
        let api = Server::new([response]);
        let daemon = start_headless(&path, &api)?;
        for _ in 0..4 {
            let snapshot = call(&path, Command::Snapshot)?;
            assert_eq!(snapshot.account, None);
            assert!(snapshot.folders.is_none());
            let warning = snapshot.warning.unwrap();
            assert!(warning.contains("validation failed") && !warning.contains(TOKEN));
            assert!(call(&path, Command::Folders).is_err());
            assert!(call(&path, Command::Restore).is_err());
        }
        drop(daemon);
        api.done();
    }
    Ok(())
}

#[test]
fn replaced_root_only_pauses_its_own_pair() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = configured(&dir.path().canonicalize()?, &[("films", 1), ("music", 3)])?;
    let music = file(3, 0, "Music", true);
    let api = Server::new([
        ok(VALIDATE, USER),
        ok(VALIDATE, USER),
        ok(
            FILMS,
            &json!({"status":"OK","file":file(1,0,"Films",false)}).to_string(),
        ),
        ok(
            "GET /v2/files/3",
            &json!({"status":"OK","file":music}).to_string(),
        ),
        ok(
            ROOT,
            &json!({"status":"OK","parent":null,"cursor":null,"files":[music]}).to_string(),
        ),
        ok(VALIDATE, USER),
    ]);
    let daemon = start_headless(&path, &api)?;
    let snapshot = settled(&path)?;
    let pairs = snapshot.folders.unwrap().pairs;
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0].name, "films");
    assert!(pairs[0].unavailable.is_some() && pairs[0].remote_path.is_none());
    assert_eq!(pairs[1].name, "music");
    assert!(pairs[1].unavailable.is_none() && !pairs[1].paused);
    assert_eq!(pairs[1].remote_path.as_deref(), Some(Path::new("/Music")));
    drop(daemon);
    api.done();
    Ok(())
}

#[test]
fn terminal_link_confirm_switch_and_logout() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let target = base.join("target");
    assert!(
        Command::new(env!("CARGO"))
            .args([
                "build",
                "--quiet",
                "--frozen",
                "-p",
                "putio-sync",
                "--target-dir"
            ])
            .arg(&target)
            .status()?
            .success()
    );
    let client = target.join("debug/putio-sync");
    let profile = base.join("p");
    fs::create_dir(&profile)?;
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o700))?;
    let local = base.join("Films");
    fs::create_dir(&local)?;
    let config = "download_limit_kib = 1\n";
    let proposed = format!(
        "{config}[folders.7.pairs.films]\nlocal = {local:?}\nremote = 1\nmode = 'download'\n"
    );
    let settings = profile.join("config.toml");
    fs::write(&settings, config)?;
    fs::write(profile.join("proposed"), &proposed)?;
    let link = |user| [ok(START, CODE), ok(CHECK, GRANT), ok(VALIDATE, user)];
    let api = Server::new(
        link(USER)
            .into_iter()
            .chain(dispatch::scan())
            .chain(dispatch::scan())
            .chain(dispatch::scan())
            .chain(link(OTHER)),
    );
    fs::write(base.join("ca.der"), &api.certificate)?;
    let mut daemon = Daemon(
        isolated(&std::env::current_exe()?, &profile)
            .args(["--exact", "service::auth::tests::terminal::isolated_owner"])
            .env("SYNC_TEST_TLS_SOCKET", api.addr.to_string())
            .stdout(Stdio::null())
            .spawn()?,
    );
    daemon.wait_for_ipc(&profile)?;
    let command = || {
        let mut cmd = isolated(&client, &profile);
        cmd.args(["--profile", "."]);
        cmd
    };
    let cli = |args: &[&str], success: bool| -> io::Result<String> {
        let out = command().args(args).output()?;
        assert_eq!(out.status.success(), success);
        let output = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        assert!(!output.contains(TOKEN) && !output.contains("ABCDEF"));
        Ok(output)
    };
    let login = |id| -> io::Result<()> {
        let pty = openpty(None, None)?;
        let mut terminal = File::from(pty.master);
        let result = command()
            .arg("login")
            .stdout(pty.slave.try_clone()?)
            .output()?;
        assert!(result.status.success());
        assert!(result.stderr.is_empty());
        let mut bytes = [0; 4096];
        let n = terminal.read(&mut bytes)?;
        let text = String::from_utf8_lossy(&bytes[..n]);
        assert!(text.contains("Enter ABCDEF at https://app.put.io/link"));
        assert!(text.contains(&format!("Signed in as account {id}.")));
        assert!(!text.contains(TOKEN));
        Ok(())
    };
    cli(&["login"], false)?;
    cli(&["login", "callback"], false)?;
    login(7)?;
    let preview = |revision| -> io::Result<String> {
        let text = cli(&["folders", "preview", "7", revision, "proposed"], true)?;
        assert!(text.contains("Northbound.mkv"));
        Ok(text
            .split_once("Confirm with: folders apply ")
            .unwrap()
            .1
            .trim()
            .to_owned())
    };
    let token = preview("1")?;
    cli(&["folders", "apply", &token], true)?;
    assert!(local.join(".putio-sync-root").is_file());
    let stale = preview("2")?;
    assert!(cli(&["logout"], true)?.contains("Signed out"));
    cli(&["folders"], false)?;
    login(8)?;
    let status = cli(&["status"], true)?;
    assert!(status.contains("account 8.") && !status.contains("Films"));
    cli(&["folders", "apply", &stale], false)?;
    cli(&["folders", "preview", "7", "2", "proposed"], false)?;
    cli(&["logout"], true)?;
    cli(&["folders"], false)?;
    assert_eq!(fs::read_to_string(settings)?, proposed);
    let db = fs::read_to_string(profile.join("sync.db"))?;
    assert!(!db.contains(TOKEN) && !db.contains("ABCDEF"));
    drop(daemon);
    api.done();
    Ok(())
}
