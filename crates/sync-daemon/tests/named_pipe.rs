#![cfg(all(windows, feature = "fixture"))]

use std::io::{self, BufRead, BufReader};
use std::process::{Command, Stdio};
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

fn call(request: Request) -> io::Result<Snapshot> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut child = daemon().spawn()?;
    let mut ready = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut ready)?;
    assert_eq!(ready.trim(), "ready");
    let result = runtime.block_on(pipe::call(u128::from(child.id()), request));
    assert!(child.wait()?.success(), "{result:?}");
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
