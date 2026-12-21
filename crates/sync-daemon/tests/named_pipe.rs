#![cfg(all(windows, feature = "fixture"))]

use std::io::{self, BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;
use sync_client::{Command as Request, Snapshot, pipe};

fn daemon() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sync-daemon"));
    command
        .env_clear()
        .env("SystemRoot", std::env::var_os("SystemRoot").unwrap())
        .arg("--fixture-pipe")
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

fn call(request: Request) -> io::Result<Snapshot> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut fixture = Fixture(daemon().spawn()?);
    let stdout = fixture.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = tx.send(BufReader::new(stdout).lines().next().transpose());
    });
    let ready = rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(io::Error::other)??;
    assert_eq!(ready.as_deref(), Some("ready"));
    let result = runtime.block_on(pipe::call(u128::from(fixture.0.id()), request));
    assert!(fixture.0.wait()?.success(), "{result:?}");
    result
}

#[test]
fn only_snapshot_crosses_the_fixture_endpoint() -> io::Result<()> {
    let denied = daemon().env("PUTIO_TOKEN", "synthetic").output()?;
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
