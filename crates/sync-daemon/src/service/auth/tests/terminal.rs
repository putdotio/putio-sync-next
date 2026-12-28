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
        self.wait_until(path, Instant::now() + HANG)
    }

    fn wait_until(&mut self, path: &Path, deadline: Instant) -> io::Result<()> {
        loop {
            match sync_client::call(path, sync_client::Command::Snapshot) {
                Ok(_) => return Ok(()),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    if let Some(status) = self.0.try_wait()? {
                        return Err(io::Error::other(format!(
                            "Owner exited before IPC: {status}"
                        )));
                    }
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("Owner still running at IPC deadline: {:?}", error.kind()),
                        ));
                    }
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
    transport.attach(state.deadlines())?;
    if let Ok(seconds) = std::env::var("SYNC_TEST_TIME") {
        transport.set_time(seconds.parse().unwrap());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let owner = if std::env::var_os("SYNC_TEST_HEADLESS").is_some() {
        Owner::headless(io::stdin().lock(), transport, Memory::default())?
    } else {
        Owner::new(Auth::with_vault(transport, Memory::default()))
    };
    let listener = crate::service::listen(profile)?;
    crate::service::serve(profile, listener, state, owner, runtime, None, None)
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
    spawn_at(path, api, input, 1_700_000_000)
}

fn spawn_at(path: &Path, api: &Server, input: &[u8], seconds: u64) -> io::Result<Daemon> {
    let mut child = awaiting_input(path, api, seconds)?;
    child.0.stdin.take().unwrap().write_all(input)?;
    Ok(child)
}

fn awaiting_input(path: &Path, api: &Server, seconds: u64) -> io::Result<Daemon> {
    fs::write(path.join("../ca.der"), &api.certificate)?;
    Ok(Daemon(
        isolated(&std::env::current_exe()?, path)
            .args(["--exact", "service::auth::tests::terminal::isolated_owner"])
            .env("SYNC_TEST_TLS_SOCKET", api.addr.to_string())
            .env("SYNC_TEST_HEADLESS", "1")
            .env("SYNC_TEST_TIME", seconds.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    ))
}

#[test]
fn truncated_deadline_blocks_startup_and_manual_retry_through_second_599() -> io::Result<()> {
    use sync_client::{Command, call};
    let dir = tempfile::tempdir()?;
    let path = configured(&dir.path().canonicalize()?, &[("films", 1)])?;
    let api = Server::new([
        ok(VALIDATE,USER), ok(VALIDATE,USER),
        Reply {
            route: FILMS.into(),
            raw: "HTTP/1.1 429 Busy\r\nRetry-After: 600\r\nContent-Length: 99\r\nConnection: close\r\n\r\ntruncated".into(),
        },
    ]);
    let daemon = start_headless(&path, &api)?;
    assert!(settled(&path)?.warning.is_some());
    assert!(
        call(&path, Command::Folders)
            .unwrap_err()
            .to_string()
            .contains("asked for a pause")
    );
    drop(daemon);
    api.done();
    let bytes = fs::read(path.join("runtime.sqlite"))?;
    for private in [TOKEN, "truncated", "Authorization"] {
        assert!(
            !bytes
                .windows(private.len())
                .any(|b| b == private.as_bytes())
        );
    }
    let silent = Server::new([]);
    let mut waiting = spawn_at(&path, &silent, TOKEN.as_bytes(), 1_700_000_599)?;
    waiting.wait_for_ipc(&path)?;
    let blocked = settled(&path)?;
    assert!(blocked.warning.unwrap().contains("asked for a pause"));
    assert!(blocked.account.is_none());
    let refused = call(&path, Command::Folders).unwrap_err().to_string();
    assert!(refused.contains("asked for a pause"));
    assert!(call(&path, Command::Stop)?.stopped);
    let started = call(&path, Command::Start)?;
    assert!(!started.stopped && started.account.is_none());
    assert!(started.warning.unwrap().contains("asked for a pause"));
    assert!(call(&path, Command::Stop)?.stopped);
    let other = tempfile::tempdir()?;
    let other_path = configured(&other.path().canonicalize()?, &[])?;
    let fresh = Server::new([ok(VALIDATE, USER)]);
    let unrelated = start_headless(&other_path, &fresh)?;
    assert_eq!(settled(&other_path)?.account, Some(7));
    drop(unrelated);
    fresh.done();
    drop(waiting);
    silent.done();
    let api = Server::new([
        ok(VALIDATE, USER),
        ok(VALIDATE, USER),
        films(0),
        root(),
        ok(VALIDATE, USER),
    ]);
    let mut restarted = spawn_at(&path, &api, TOKEN.as_bytes(), 1_700_000_600)?;
    restarted.wait_for_ipc(&path)?;
    assert!(settled(&path)?.stopped);
    call(&path, Command::Start)?;
    let valid = settled(&path)?;
    assert_eq!(valid.account, Some(7));
    assert!(valid.warning.is_none() && valid.folders.unwrap().pairs[0].unavailable.is_none());
    drop(restarted);
    api.done();
    Ok(())
}

#[test]
fn unusual_reset_remains_visible_and_ends_after_one_hour() -> io::Result<()> {
    use sync_client::{Command, call};
    for reset in [1_700_086_400_u64, 1_700_000_600_000] {
        let until = 1_700_003_600;
        let dir = tempfile::tempdir()?;
        let path = configured(&dir.path().canonicalize()?, &[])?;
        let api = Server::new([Reply {
            route: VALIDATE.into(),
            raw: format!(
                "HTTP/1.1 429 Busy\r\nRetry-After: 600\r\nX-RateLimit-Reset: {reset}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        }]);
        let daemon = start_headless(&path, &api)?;
        drop(daemon);
        api.done();
        let silent = Server::new([]);
        let mut waiting = spawn_at(&path, &silent, TOKEN.as_bytes(), 1_700_003_599)?;
        waiting.wait_for_ipc(&path)?;
        let warning = settled(&path)?.warning.unwrap();
        assert!(warning.contains("a pause of 1 min."), "{warning}");
        assert!(call(&path, Command::Folders).is_err());
        drop(waiting);
        silent.done();
        let api = Server::new([ok(VALIDATE, USER)]);
        let mut restarted = spawn_at(&path, &api, TOKEN.as_bytes(), until)?;
        restarted.wait_for_ipc(&path)?;
        assert_eq!(settled(&path)?.account, Some(7));
        drop(restarted);
        api.done();
    }
    Ok(())
}

#[test]
fn interrupted_frame_during_startup_expires_without_dispatch() -> io::Result<()> {
    use std::os::unix::net::UnixStream;
    use sync_client::{Command, SOCKET, call};
    let dir = tempfile::tempdir()?;
    let path = configured(&dir.path().canonicalize()?, &[("films", 1)])?;
    let api = Server::gated(
        [
            ok(VALIDATE, USER),
            ok(VALIDATE, USER),
            films(0),
            root(),
            ok(VALIDATE, USER),
        ],
        Some(FILMS),
    );
    let daemon = start_headless(&path, &api)?;
    api.stalled.recv_timeout(HANG).unwrap();
    let logout = format!("[{},\"Logout\"]", sync_client::wire::VERSION);
    for prefix in [&b""[..], logout.as_bytes()] {
        let mut interrupted = UnixStream::connect(path.join(SOCKET))?;
        interrupted.set_read_timeout(Some(HANG))?;
        interrupted.write_all(prefix)?;
        let pending = call(&path, Command::Snapshot)?;
        assert_eq!(interrupted.read(&mut [0])?, 0);
        assert_eq!(pending.account, Some(7));
        assert_eq!(pending.revision, 2);
        assert_eq!(
            pending.warning.as_deref(),
            Some("Looking for your folders on put.io...")
        );
    }
    // The scan still waits, so its end did not close these connections.
    assert!(shows(
        &call(&path, Command::Snapshot)?,
        "Looking for your folders on put.io..."
    ));
    api.release.send(()).unwrap();
    let complete = settled(&path)?;
    assert_eq!(complete.account, Some(7));
    assert!(complete.warning.is_none() && complete.folders.unwrap().pairs[0].unavailable.is_none());
    assert_eq!(call(&path, Command::Logout)?.account, None);
    assert_eq!(call(&path, Command::Snapshot)?.account, None);
    drop(daemon);
    api.done();
    Ok(())
}

#[test]
fn stop_joins_the_scan_and_restart_needs_explicit_start() -> io::Result<()> {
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
    api.stalled.recv_timeout(HANG).unwrap();
    assert!(call(&path, Command::Stop)?.stopped);
    drop(daemon);
    api.done();
    let silent = Server::new([]);
    let stopped = start_headless(&path, &silent)?;
    assert!(settled(&path)?.stopped);
    assert!(call(&path, Command::Folders).is_err());
    drop(stopped);
    silent.done();
    let api = Server::new([
        ok(VALIDATE, USER),
        ok(VALIDATE, USER),
        films(0),
        root(),
        ok(VALIDATE, USER),
    ]);
    let restarted = start_headless(&path, &api)?;
    assert!(settled(&path)?.stopped);
    let active = call(&path, Command::Start)?;
    assert!(!active.stopped);
    assert_eq!(active.account, Some(7));
    assert!(active.folders.unwrap().pairs[0].unavailable.is_none());
    drop(restarted);
    api.done();
    Ok(())
}

fn start_headless(path: &Path, api: &Server) -> io::Result<Daemon> {
    let mut child = spawn_headless(path, api, TOKEN.as_bytes())?;
    child.wait_for_ipc(path)?;
    while shows(
        &sync_client::call(path, sync_client::Command::Snapshot)?,
        "Signing in.",
    ) {
        thread::sleep(Duration::from_millis(5));
    }
    Ok(child)
}

fn shows(status: &sync_client::Snapshot, text: &str) -> bool {
    status.warning.as_deref() == Some(text)
}

fn settled(path: &Path) -> io::Result<sync_client::Snapshot> {
    let deadline = Instant::now() + HANG;
    loop {
        let status = sync_client::call(path, sync_client::Command::Snapshot)?;
        if !shows(&status, "Looking for your folders on put.io...")
            && !shows(&status, "Signing in.")
        {
            return Ok(status);
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
}

/// The folder pair is there, and nothing claims to know its place on put.io.
fn only_named(status: &sync_client::Snapshot) {
    let pair = &status.folders.as_ref().unwrap().pairs[0];
    assert_eq!((pair.name.as_str(), &pair.remote_path), ("films", &None));
    assert_eq!(pair.unavailable, None);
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
    api.stalled.recv_timeout(HANG).unwrap();
    let pending = call(&path, Command::Snapshot)?;
    assert_eq!(
        pending.warning.as_deref(),
        Some("Looking for your folders on put.io...")
    );
    assert_eq!(pending.account, Some(7));
    only_named(&pending);
    let failed = settled(&path)?;
    assert!(failed.warning.is_some());
    only_named(&failed);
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
    api.stalled.recv_timeout(HANG).unwrap();
    // Less than the 10 seconds after which the scan itself gives up.
    let deadline = Instant::now() + Duration::from_secs(8);
    assert_eq!(call(&path, Command::Logout)?.account, None);
    let status = call(&path, Command::Snapshot)?;
    assert!(status.account.is_none() && status.folders.is_none());
    assert!(shows(
        &status,
        "Not signed in. Restart the daemon to supply a credential."
    ));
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
        let refused = !limited && failure.raw.starts_with("HTTP/1.1 503");
        let api = Server::new(
            [ok(VALIDATE, USER), ok(VALIDATE, USER), failure]
                .into_iter()
                .chain(refused.then(|| ok(VALIDATE, USER))),
        );
        let daemon = start_headless(&path, &api)?;
        for _ in 0..4 {
            let status = settled(&path)?;
            assert_eq!(status.account, Some(7));
            assert_eq!(status.revision, 2);
            let warning = if refused {
                let pairs = &status.folders.as_ref().unwrap().pairs;
                pairs[0].unavailable.clone()
            } else {
                only_named(&status);
                status.warning
            };
            assert!(!warning.unwrap().contains(TOKEN));
            if limited {
                assert!(
                    call(&path, Command::Folders)
                        .unwrap_err()
                        .to_string()
                        .contains("asked for a pause")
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
    let mut bad = awaiting_input(&path, &api, 1_700_000_000)?;
    let timeout = bad.wait_until(&path, Instant::now()).unwrap_err();
    assert_eq!(timeout.kind(), io::ErrorKind::TimedOut);
    assert_eq!(
        timeout.to_string(),
        "Owner still running at IPC deadline: NotFound"
    );
    bad.0.stdin.take().unwrap().write_all(b"two\nlines")?;
    let error = bad.wait_for_ipc(&path).unwrap_err();
    let status = bad.0.try_wait()?.expect("owner must have exited");
    assert!(!status.success());
    assert_eq!(
        error.to_string(),
        format!("Owner exited before IPC: {status}")
    );
    assert!(!path.join(sync_client::SOCKET).exists());
    api.done();
    for (response, reason) in [
        (reply(VALIDATE, 401, TOKEN), "validation failed"),
        (
            reply(VALIDATE, 503, r#"{"error_type":"invalid_token"}"#),
            "validation failed",
        ),
        (limited(VALIDATE, 401), "validation failed"),
        (limited(VALIDATE, 429), "not checked yet"),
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
            assert!(warning.contains(reason) && !warning.contains(TOKEN));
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

fn build_cli(base: &Path) -> io::Result<std::path::PathBuf> {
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
    Ok(target.join("debug/putio-sync"))
}

#[test]
fn plan_polls_both_trees_without_changing_the_profile_or_files() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let client = build_cli(&base)?;
    let profile = configured(&base, &[("films", 1)])?;
    let local = base.join("films");
    let movie = "Northbound (2019).mkv";
    let bytes = (!42_u64).to_be_bytes();
    fs::write(local.join(movie), bytes)?;
    fs::write(local.join("hidden.tmp"), "excluded")?;
    let settings = profile.join("config.toml");
    let config =
        fs::read_to_string(&settings)?.replace("'download'", "'two-way'\nexclude = ['hidden.tmp']");
    let catalog = crate::service::folders::fixture()?;
    {
        let mut state = Profile::open(&profile)?;
        let token = state.preview(&catalog, 2, config.clone())?.token.clone();
        state.apply(&catalog, &token, |_| Ok(()))?;
        std::os::unix::fs::symlink("hidden.tmp", local.join("link"))?;
    }
    let database = fs::read(profile.join("sync.db"))?;
    let marker = fs::read(local.join(".putio-sync-root"))?;
    let mut remote = file(2, 1, movie, false);
    remote["size"] = json!(9);
    remote["crc32"] = json!("be9916bf");
    let listing = json!({
        "status": "OK", "parent": {"id": 1, "file_type": "FOLDER"},
        "cursor": null, "total": 3,
        "files": [remote, file(3,1,"HIDDEN.tmp",false), file(4,1,"link",false)]
    })
    .to_string();
    let scan = || {
        [
            ok(VALIDATE, USER),
            films(0),
            root(),
            ok(LIST, &listing),
            ok(VALIDATE, USER),
        ]
    };
    let api = Server::new(
        [
            ok(VALIDATE, USER),
            ok(VALIDATE, USER),
            films(0),
            root(),
            ok(VALIDATE, USER),
        ]
        .into_iter()
        .chain(scan())
        .chain(scan())
        .chain([
            ok(VALIDATE, USER),
            films(0),
            root(),
            first_page(),
            reply(MORE, 503, TOKEN),
        ])
        .chain(scan())
        .chain(scan())
        .chain(scan())
        .chain(scan()),
    );
    let daemon = start_headless(&profile, &api)?;
    assert!(settled(&profile)?.warning.is_none());
    let rescan = isolated(&client, &profile)
        .args(["--profile", ".", "operation", "rescan", "7", "3", "films"])
        .output()?;
    assert!(!rescan.status.success());
    assert!(String::from_utf8_lossy(&rescan.stderr).contains("works only in test builds"));
    let plan = |account, success: bool| -> io::Result<String> {
        let output = isolated(&client, &profile)
            .args(["--profile", ".", "plan", account, "films"])
            .output()?;
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains(TOKEN) && !String::from_utf8_lossy(&output.stderr).contains(TOKEN));
        assert_eq!(
            output.status.success(),
            success,
            "{text} {:?}",
            output.stderr
        );
        if !success {
            assert!(text.is_empty());
        }
        Ok(text)
    };
    plan("8", false)?;
    let first = plan("7", true)?;
    assert_eq!(first, plan("7", true)?);
    assert_eq!(
        first
            .split_once("Read-only plan for films. No files changed.\n")
            .unwrap()
            .1,
        "Changes proposed: 3.\nWaiting for a checksum from put.io | \"HIDDEN-3.tmp\" | remote 3\nConflict: keep both copies | \"Northbound (2019).mkv\" | remote 2\nWaiting for a checksum from put.io | \"link-4\" | remote 4\n"
    );
    plan("7", false)?;
    fs::write(local.join("new"), "new")?;
    assert!(plan("7", true)?.contains("Upload | \"new\""));
    let away = base.join("away");
    fs::rename(&local, &away)?;
    plan("7", false)?;
    assert!(!local.try_exists()?);
    fs::rename(&away, &local)?;
    fs::remove_file(local.join("new"))?;
    assert_eq!(first, plan("7", true)?);
    let edited = format!("speed = 3\n{config}");
    fs::write(&settings, &edited)?;
    let changes = |text: &str| {
        text.split_once("Read-only")
            .map(|(_, rest)| rest.to_owned())
    };
    assert_eq!(changes(&plan("7", true)?), changes(&first));
    assert_eq!(fs::read_to_string(settings)?, edited);
    assert_eq!(fs::read(profile.join("sync.db"))?, database);
    assert_eq!(fs::read(local.join(".putio-sync-root"))?, marker);
    assert_eq!(fs::read(local.join(movie))?, bytes);
    assert_eq!(fs::read(local.join("hidden.tmp"))?, b"excluded");
    assert_eq!(fs::read_link(local.join("link"))?, Path::new("hidden.tmp"));
    assert_eq!(fs::read_dir(local)?.count(), 4);
    drop(daemon);
    api.done();
    Ok(())
}

#[test]
fn terminal_link_confirm_switch_and_logout() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let client = build_cli(&base)?;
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
    let named = r#"{"status":"OK","info":{"user_id":7,"username":"seven","download_token":"fixture-media"}}"#;
    let link = |user| {
        [
            ok(START, CODE),
            ok(CHECK, GRANT),
            ok(VALIDATE, user),
            ok("GET /v2/account/info?download_token=1", named),
        ]
    };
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
        use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};

        let pty = openpty(None, None)?;
        fcntl(&pty.master, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        fcntl(&pty.slave, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        fcntl(&pty.master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
        let mut terminal = File::from(pty.master);
        let result = command()
            .arg("login")
            .stdout(pty.slave.try_clone()?)
            .output()?;
        assert!(result.status.success());
        assert!(result.stderr.is_empty());
        let deadline = Instant::now() + HANG;
        let confirmation = if id == 7 {
            "Signed in as seven."
        } else {
            "Signed in."
        };
        let mut bytes = Vec::new();
        let mut chunk = [0; 32];
        loop {
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match terminal.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => bytes.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if bytes.ends_with(b"\n")
                        && String::from_utf8_lossy(&bytes).contains(confirmation)
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
            assert!(bytes.len() <= 4096);
        }
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("Open put.io/link and enter ABCDEF."));
        assert!(text.contains(confirmation));
        assert!(!text.contains(TOKEN));
        Ok(())
    };
    cli(&["login"], false)?;
    cli(&["login", "callback"], false)?;
    login(7)?;
    let user = || -> io::Result<_> {
        let snapshot = sync_client::call(&profile, sync_client::Command::Snapshot)?;
        Ok((snapshot.account, snapshot.user))
    };
    assert_eq!(user()?, (Some(7), Some("seven".into())));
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
    // put.io answered with the name of account 7.
    assert_eq!(user()?, (Some(8), None));
    let status = cli(&["snapshot"], true)?;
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
