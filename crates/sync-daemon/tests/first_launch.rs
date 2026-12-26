#![cfg(all(feature = "fixture", any(target_os = "macos", target_os = "linux")))]

use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
use nix::pty::openpty;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use sync_testkit::api::Fixture;

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn isolated(program: &Path, root: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .current_dir(root)
        .env("HOME", root)
        .stdin(Stdio::null());
    command
}

fn expect(terminal: &mut File, needle: &str) -> io::Result<String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut output = Vec::new();
    let mut buf = [0; 2048];
    while Instant::now() < deadline && output.len() < 32 * 1024 {
        match terminal.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => output.extend_from_slice(&buf[..n]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(error) => return Err(error),
        }
        let text = String::from_utf8_lossy(&output);
        if text
            .split_once(needle)
            .is_some_and(|(_, tail)| tail.contains("q + Enter to quit"))
        {
            return Ok(text.into_owned());
        }
    }
    Err(io::Error::other(format!(
        "Missing terminal output: {needle}"
    )))
}

#[test]
fn preview_preconfigured_folders_in_a_terminal_then_confirm_from_cli() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let target = base.join("build");
    let built = Command::new(env!("CARGO"))
        .args(["build", "--frozen", "-p", "putio-sync", "--target-dir"])
        .arg(&target)
        .status()?;
    assert!(built.success());
    let client = target.join("debug/putio-sync");
    let fixture = Fixture::start(42)?;
    let root = base.join("profile");
    fs::create_dir(&root)?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    fs::write(root.join("endpoint"), &fixture.address)?;
    fs::write(root.join("credential"), &fixture.token)?;
    let films = base.join("Films");
    fs::create_dir_all(films.join("Extras/cache"))?;
    symlink(&films, films.join("Extras/cache/loop"))?;
    let config = format!(
        "download_limit_kib = 100\n[folders.7.pairs.films]\nlocal = {films:?}\nremote = 1\nmode = 'download'\nexclude = ['**/cache/**']\n"
    );
    let file = root.join("config.toml");
    fs::write(&file, &config)?;
    let start = || {
        isolated(Path::new(env!("CARGO_BIN_EXE_sync-daemon")), &root)
            .arg(".")
            .spawn()
            .map(Process)
    };
    let daemon = start()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while sync_client::call(&root, sync_client::Command::Snapshot).is_err() {
        assert!(Instant::now() < deadline, "the daemon does not answer");
        std::thread::sleep(Duration::from_millis(5));
    }
    let pty = openpty(None, None)?;
    fcntl(&pty.master, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    fcntl(&pty.slave, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    fcntl(&pty.master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
    let mut terminal = File::from(pty.master);
    let tui = Process(
        isolated(&client, &root)
            .args(["--profile", ".", "tui"])
            .stdin(pty.slave.try_clone()?)
            .stdout(pty.slave)
            .spawn()?,
    );
    expect(&mut terminal, "config.toml has folder changes.")?;
    writeln!(terminal, "folders preview 7 1 config.toml")?;
    let preview = expect(&mut terminal, "Confirm with:")?;
    assert!(preview.contains("local folder | excluded | \"Extras/cache\""));
    assert!(preview.contains("remote 6 folder | excluded | \"Extras/cache\""));
    let token = preview
        .lines()
        .find_map(|line| line.strip_prefix("Confirm with: folders apply "))
        .expect("preview token");
    assert!(!films.join(".putio-sync-root").try_exists()?);
    assert_eq!(fs::read_to_string(&file)?, config);
    let result = isolated(&client, &root)
        .args(["--profile", ".", "folders", "apply", token])
        .output()?;
    assert!(result.status.success(), "{:?}", result.stderr);
    expect(&mut terminal, "films | download")?;
    drop(daemon);
    expect(&mut terminal, "Disconnected")?;
    let restarted = start()?;
    let restored = expect(&mut terminal, "films | download")?;
    assert!(restored.contains("Revision 2"));
    assert_eq!(fs::read_to_string(file)?, config);
    assert!(films.join(".putio-sync-root").is_file());
    drop(tui);
    drop(restarted);
    assert_eq!(fixture.finish()?.requests, [sync_testkit::api::VALIDATE; 2]);
    Ok(())
}
