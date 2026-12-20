use super::*;
use nix::pty::openpty;
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use sync_core::profile::Profile;

struct Daemon(Child);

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
    let auth = Auth::new(transport, Some(Box::new(Memory::default())));
    crate::service::serve(
        profile,
        Profile::open(profile)?,
        Owner::test(auth),
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?,
    )
}

fn isolated(path: &Path, profile: &Path) -> Command {
    let mut cmd = Command::new(path);
    cmd.current_dir(profile)
        .env_clear()
        .env("HOME", profile)
        .stdin(Stdio::null());
    cmd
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
    let deadline = Instant::now() + Duration::from_secs(10);
    while !profile.join(sync_client::SOCKET).try_exists()? {
        assert!(daemon.0.try_wait()?.is_none() && Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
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
