#![cfg(all(windows, feature = "fixture"))]

use std::io::{self, BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;
use sync_client::{Command as Request, Snapshot, pipe};

fn daemon(mode: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sync-daemon"));
    command
        .env_clear()
        .env("SystemRoot", std::env::var_os("SystemRoot").unwrap())
        .arg(mode)
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    command
}

struct Fixture(Child);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Owner {
    fixture: Fixture,
    ready: mpsc::Receiver<io::Result<String>>,
}

impl Owner {
    fn spawn(command: &mut Command) -> io::Result<Self> {
        let mut fixture = Fixture(command.spawn()?);
        let stdout = fixture.0.stdout.take().unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self { fixture, ready: rx })
    }

    fn ready(&self) -> io::Result<u32> {
        let ready = self
            .ready
            .recv_timeout(Duration::from_secs(10))
            .map_err(io::Error::other)??;
        assert_eq!(ready, "ready");
        Ok(self.fixture.0.id())
    }

    fn call(&self, request: Request) -> io::Result<Snapshot> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(pipe::call(u128::from(self.ready()?), request))
    }
}

fn client(root: &std::path::Path, pid: u32, args: &[&str]) -> io::Result<Command> {
    let client = std::env::var_os("SYNC_FIXTURE_CLIENT").ok_or(io::ErrorKind::NotFound)?;
    let mut command = Command::new(client);
    command
        .env_clear()
        .env("SystemRoot", std::env::var_os("SystemRoot").unwrap())
        .current_dir(root)
        .arg(pid.to_string())
        .args(args);
    Ok(command)
}

#[test]
#[ignore = "requires the built Windows fixture-client example"]
fn concurrent_clients_can_publish_only_one_edit_per_revision() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let root = scratch.path();
    std::fs::write(root.join("config.toml"), "download_limit_kib = 100\n")?;
    std::fs::write(root.join("shared-state.fixture"), "sync-shared-state-v1")?;
    let launch = || Owner::spawn(daemon("--fixture-shared").current_dir(root));
    let owner = launch()?;
    let pid = owner.ready()?;
    use std::io::{Read, Write};
    let edit = |limit| -> io::Result<Owner> {
        Owner::spawn(
            client(root, pid, &["set-limit", limit, "1"])?
                .env("SYNC_FIXTURE_BARRIER", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
    };
    let mut clients = [(edit("250")?, 250), (edit("333")?, 333)];
    for (child, _) in &clients {
        child.ready()?;
    }
    for (child, _) in &mut clients {
        child.fixture.0.stdin.take().unwrap().write_all(&[1])?;
    }
    let mut winner = None;
    for (mut child, limit) in clients {
        let mut stderr = String::new();
        child
            .fixture
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)?;
        let status = child.fixture.0.wait()?;
        let lines = child.ready.into_iter().collect::<io::Result<Vec<_>>>()?;
        if status.success() {
            assert!(winner.replace(limit).is_none(), "both edits succeeded");
            assert!(stderr.is_empty());
            assert_eq!(
                lines,
                [format!("Revision 2 | Download limit: {limit} KiB/s")]
            );
        } else {
            assert!(lines.is_empty());
            assert!(stderr.contains(sync_core::limit::STALE), "{stderr}");
        }
    }
    let limit = winner.expect("neither edit succeeded");
    owner.ready()?;
    let current = owner.call(Request::Snapshot)?;
    assert_eq!((current.revision, current.download_limit_kib), (2, limit));
    drop(owner);
    assert!(!root.join("limit-3.toml").try_exists()?);
    assert_eq!(launch()?.call(Request::Snapshot)?, current);
    scratch.close()
}

#[test]
#[ignore = "requires the built Windows fixture-client example"]
fn separate_clients_observe_the_saved_limit() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let root = scratch.path();
    std::fs::write(root.join("config.toml"), "download_limit_kib = 100\n")?;
    std::fs::write(root.join("shared-state.fixture"), "sync-shared-state-v1")?;
    let launch = || Owner::spawn(daemon("--fixture-shared").current_dir(root));
    let expect = |owner: &Owner, args: &[&str], expected: &str| -> io::Result<()> {
        let output = client(root, owner.ready()?, args)?.output()?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
        assert!(output.stderr.is_empty());
        Ok(())
    };
    let owner = launch()?;
    expect(
        &owner,
        &["status"],
        "Revision 1 | Download limit: 100 KiB/s",
    )?;
    let saved = "Revision 2 | Download limit: 250 KiB/s";
    expect(&owner, &["set-limit", "250", "1"], saved)?;
    expect(&owner, &["status"], saved)?;
    let stale = client(root, owner.ready()?, &["set-limit", "333", "1"])?.output()?;
    assert!(!stale.status.success());
    assert!(stale.stdout.is_empty());
    assert!(String::from_utf8_lossy(&stale.stderr).contains(sync_core::limit::STALE));
    drop(owner);
    expect(&launch()?, &["status"], saved)?;
    scratch.close()
}

fn call(request: Request) -> io::Result<Snapshot> {
    let mut owner = Owner::spawn(&mut daemon("--fixture-pipe"))?;
    let result = owner.call(request);
    assert!(owner.fixture.0.wait()?.success(), "{result:?}");
    result
}

#[test]
fn only_snapshot_crosses_the_fixture_endpoint() -> io::Result<()> {
    let denied = daemon("--fixture-pipe")
        .env("PUTIO_TOKEN", "synthetic")
        .output()?;
    assert!(!denied.status.success());
    assert!(denied.stdout.is_empty());
    let snapshot = call(Request::Snapshot)?;
    assert!(snapshot.stopped);
    assert_eq!(snapshot.account, None);
    assert_eq!(
        (
            snapshot.cursor,
            snapshot.revision,
            snapshot.download_limit_kib
        ),
        (0, 1, 100)
    );
    assert_eq!(
        call(Request::Start).unwrap_err().to_string(),
        "The Windows fixture only supports status."
    );
    Ok(())
}

#[test]
fn missing_ack_keeps_the_saved_edit_and_the_same_owner() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let root = scratch.path();
    std::fs::write(root.join("config.toml"), "download_limit_kib = 100\n")?;
    std::fs::write(root.join("shared-state.fixture"), "sync-shared-state-v1")?;
    let launch = || Owner::spawn(daemon("--fixture-shared").current_dir(root));
    let owner = launch()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let saved = runtime.block_on(pipe::disconnect_before_ack(
        u128::from(owner.ready()?),
        Request::SetLimit {
            revision: 1,
            kib: 250,
        },
    ))?;
    assert_eq!((saved.revision, saved.download_limit_kib), (2, 250));
    assert_eq!(owner.call(Request::Snapshot)?, saved);
    assert_eq!(
        owner
            .call(Request::SetLimit {
                revision: 1,
                kib: 333
            })
            .unwrap_err()
            .to_string(),
        sync_core::limit::STALE
    );
    drop(owner);
    assert!(!root.join("limit-3.toml").try_exists()?);
    assert_eq!(launch()?.call(Request::Snapshot)?, saved);
    scratch.close()
}

#[test]
fn independent_connections_share_the_acknowledged_limit_after_kill() -> io::Result<()> {
    use std::fs;
    let scratch = tempfile::tempdir()?;
    let root = scratch.path();
    let initial = "# Keep me\r\ndownload_limit_kib  =  100   # KiB/s\r\n";
    fs::write(root.join("config.toml"), initial)?;
    fs::write(root.join("shared-state.fixture"), "sync-shared-state-v1")?;
    let launch = || Owner::spawn(daemon("--fixture-shared").current_dir(root));
    let first = launch()?;
    let before = first.call(Request::Snapshot)?;
    assert_eq!((before.revision, before.download_limit_kib), (1, 100));
    let competing = daemon("--fixture-shared").current_dir(root).output()?;
    assert!(!competing.status.success());
    assert!(competing.stdout.is_empty());
    let saved = first.call(Request::SetLimit {
        revision: 1,
        kib: 250,
    })?;
    assert_eq!((saved.revision, saved.download_limit_kib), (2, 250));
    assert_eq!(first.call(Request::Snapshot)?, saved);
    assert_eq!(
        first
            .call(Request::SetLimit {
                revision: 1,
                kib: 333
            })
            .unwrap_err()
            .to_string(),
        sync_core::limit::STALE
    );
    drop(first);
    let second = launch()?;
    assert_eq!(second.call(Request::Snapshot)?, saved);
    let next = second.call(Request::SetLimit {
        revision: 2,
        kib: 333,
    })?;
    assert_eq!((next.revision, next.download_limit_kib), (3, 333));
    drop(second);
    assert_eq!(launch()?.call(Request::Snapshot)?, next);
    assert_eq!(fs::read_to_string(root.join("config.toml"))?, initial);
    assert_eq!(
        fs::read_to_string(root.join("limit-3.toml"))?,
        initial.replace("100", "333")
    );
    scratch.close()
}
