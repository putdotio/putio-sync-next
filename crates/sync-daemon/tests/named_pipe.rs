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

    fn call(&self, request: Request) -> io::Result<Snapshot> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let ready = self
            .ready
            .recv_timeout(Duration::from_secs(10))
            .map_err(io::Error::other)??;
        assert_eq!(ready, "ready");
        runtime.block_on(pipe::call(u128::from(self.fixture.0.id()), request))
    }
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
