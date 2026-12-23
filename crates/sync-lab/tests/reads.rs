#![cfg(any(target_os = "macos", target_os = "linux"))]

use rusqlite::Connection;
use std::fs;
use std::io;
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Action, Command};
use sync_lab::{Lab, Library};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const LARGE: u64 = 96 * 1024 * 1024;
const SMALL: u64 = 400;

#[test]
fn existing_files_are_read_once_while_commands_still_answer() -> io::Result<()> {
    let mut library = Library::new(19);
    let remote = library.folder(0, "Films");
    let large = library.file(remote, "large.mkv", LARGE);
    let small: Vec<_> = (0..SMALL)
        .map(|index| library.file(remote, format!("{index}.srt"), 100))
        .collect();
    let missing = library.file(remote, "missing.mkv", 10);
    let bytes = |id| library.bytes(id);
    let (large, mut copies) = (
        bytes(large)?,
        small
            .iter()
            .map(|id| bytes(*id))
            .collect::<io::Result<Vec<_>>>()?,
    );
    let lab = Lab::new(DAEMON, library)?;
    let local = lab.local("films")?;
    copies[7][50] ^= 1;
    fs::write(local.join("large.mkv"), large)?;
    for (index, bytes) in copies.iter().enumerate() {
        fs::write(local.join(format!("{index}.srt")), bytes)?;
    }
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, remote)?;

    let first = daemon.plan("films")?;
    let count = |action| first.iter().filter(|item| item.action == action).count();
    assert_eq!(count(Action::Checking) as u64, SMALL + 1);
    assert_eq!(count(Action::Download), 1);
    let start = Instant::now();
    daemon.call(Command::Snapshot)?;
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );

    let expected = [
        ("7.srt", small[7], Action::Conflict),
        ("missing.mkv", missing, Action::Download),
    ];
    let check = |plan: Vec<sync_client::PlanItem>| {
        let found: Vec<_> = plan
            .iter()
            .map(|item| {
                (
                    item.path.to_str().unwrap(),
                    item.remote.unwrap(),
                    item.action,
                )
            })
            .collect();
        assert_eq!(found, expected);
    };
    check(daemon.settled_plan("films")?);
    daemon.call(Command::Stop)?;
    let db = Connection::open(lab.profile().join("runtime.sqlite")).map_err(io::Error::other)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let query = "SELECT count(*) FROM digests";
        let saved = db.query_row(query, [], |row| row.get::<_, u64>(0));
        if saved.as_ref().is_ok_and(|saved| *saved == SMALL + 1) {
            break;
        }
        assert!(Instant::now() < deadline, "{saved:?}");
        thread::sleep(Duration::from_millis(10));
    }
    drop(db);
    daemon.kill()?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.call(Command::Start)?;
    check(daemon.plan("films")?);

    copies[9][50] ^= 1;
    fs::write(local.join("9.srt"), &copies[9])?;
    let action = |plan: &[sync_client::PlanItem]| {
        let item = plan.iter().find(|item| item.remote == Some(small[9]));
        item.map(|item| item.action)
    };
    assert_eq!(action(&daemon.plan("films")?), Some(Action::Checking));
    let settled = daemon.settled_plan("films")?;
    assert_eq!(action(&settled), Some(Action::Conflict));
    assert_eq!(settled.len(), 3);
    Ok(())
}
