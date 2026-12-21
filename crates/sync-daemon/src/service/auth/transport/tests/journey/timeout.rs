use super::*;
use crate::service::auth::transport::tests::{TIMEOUT, exercise};
use putio_sdk::Cause;
use std::sync::mpsc;

async fn advance_after_acceptance(accepted: mpsc::Receiver<()>, seconds: u64) {
    tokio::task::spawn_blocking(move || accepted.recv_timeout(TIMEOUT))
        .await
        .unwrap()
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(seconds)).await;
    tokio::time::resume();
}

fn expect_timeout(result: io::Result<Phase>) {
    let error = result.unwrap_err().downcast::<putio_sdk::Error>().unwrap();
    assert_eq!(error.kind, ErrorKind::Transport);
    let Some(Cause::Transport(cause)) = error.cause else {
        panic!("expected a transport timeout");
    };
    assert_eq!(cause.kind(), io::ErrorKind::TimedOut);
}

#[test]
fn final_patch_timeout_reopens_without_replaying_the_write() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, local) = seed(scratch.path())?;
    let (notify, stalled) = mpsc::channel();
    let owner = root.clone();
    let stored = exercise(
        [
            ("POST", Reply::Headers(CREATED)),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Stall(notify)),
            ("HEAD", Reply::Offset),
        ],
        async move |server| {
            let task = tokio::task::spawn_blocking(move || -> io::Result<()> {
                let attempt = attempts(&owner, server);
                expect_timeout(attempt(9));
                check_pending(&owner, Phase::Bound, (0, 9))?;
                assert_eq!(attempt(9)?, Phase::ReceiptUnknown);
                assert_eq!(attempt(9).unwrap_err().kind(), io::ErrorKind::InvalidData);
                Ok(())
            });
            advance_after_acceptance(stalled, 11).await;
            task.await.unwrap().unwrap();
        },
    );
    assert_eq!(stored, DATA);
    assert_eq!(fs::read(local.join(NAME))?, DATA);
    check_pending(&root, Phase::ReceiptUnknown, (9, 9))?;
    check_private(&root)
}

#[test]
fn delayed_patch_times_out_then_restarts_at_the_server_offset() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, local) = seed(scratch.path())?;
    let (first, delayed) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let (second, stalled) = mpsc::channel();
    let owner = root.clone();
    let stored = exercise(
        [
            ("POST", Reply::Headers(CREATED)),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Delay(first, wait, None)),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Stall(second)),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Complete),
        ],
        async move |server| {
            fs::write(owner.join("../ca.der"), &server.certificate).unwrap();
            let address = server.addr;
            let profile = owner.clone();
            let task = tokio::task::spawn_blocking(move || -> io::Result<()> {
                let attempt = attempts(&profile, server);
                assert_eq!(attempt(2)?, Phase::Bound);
                check_pending(&profile, Phase::Bound, (2, 2))?;
                expect_timeout(attempt(4));
                check_pending(&profile, Phase::Bound, (2, 6))
            });
            advance_after_acceptance(delayed, 3).await;
            release.send(()).unwrap();
            advance_after_acceptance(stalled, 11).await;
            task.await.unwrap().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .env_clear()
                .env("HOME", &owner)
                .current_dir(&owner)
                .env("SYNC_TEST_RESUME_SOCKET", address.to_string())
                .args([
                    "--exact",
                    "service::auth::transport::tests::journey::timeout::resume_owner",
                ])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        },
    );
    assert_eq!(stored, DATA);
    assert_eq!(fs::read(local.join(NAME))?, DATA);
    check_pending(&root, Phase::Confirmed(Completion::File(42)), (9, 9))?;
    check_private(&root)
}

#[test]
fn resume_owner() -> io::Result<()> {
    let Ok(address) = std::env::var("SYNC_TEST_RESUME_SOCKET") else {
        return Ok(());
    };
    let root = std::env::current_dir()?;
    check_pending(&root, Phase::Bound, (2, 6))?;
    let server = Endpoint {
        addr: address.parse().map_err(io::Error::other)?,
        certificate: fs::read(root.join("../ca.der"))?,
        length: 9,
        crc: crc32fast::hash(DATA),
    };
    let slot = Location::mock(&root, 7, REQUEST, server.length);
    slot.save(&Upload::restore(LOCATION, server.length).unwrap())
        .unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async move {
            tokio::task::spawn_blocking(move || {
                let attempt = attempts_with_slot(&root, server, slot);
                assert_eq!(
                    attempt(9, 110).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
                assert_eq!(attempt(9, 112)?, Phase::Confirmed(Completion::File(42)));
                Ok(())
            })
            .await
            .unwrap()
        })
}
