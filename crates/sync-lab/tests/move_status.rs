#![cfg(any(target_os = "macos", target_os = "linux"))]
//! The CLI reads the saved Stop after the owner has exited. An unanswered
//! rename must remain visible even when no daemon can supply a snapshot.

use std::os::unix::fs::MetadataExt;
use std::{fs, io};
use sync_client::{Command, State, call};
use sync_lab::installed::{Installed, OFF, STOPPED, done, off, wait};
use sync_lab::{ACCOUNT, Library};

fn stopped_after_move(
    acknowledged: bool,
    small_drive: Option<tempfile::TempDir>,
) -> io::Result<()> {
    let mut library = Library::new(227);
    let remote = library.folder(0, "Films");
    let file = library.file(remote, "before.mkv", 1024);
    let original = library.bytes(file)?;
    let mut sync = Installed::new(
        env!("CARGO_BIN_EXE_lab-cli"),
        env!("CARGO_BIN_EXE_lab-daemon"),
        library,
    )?;
    let full = small_drive.is_some();
    if let Some(home) = small_drive {
        sync.home = home;
    }
    let local = sync.lab.local("films")?;
    let before = local.join("before.mkv");
    let after = local.join("after.mkv");
    let gate = sync.lab.profile().with_file_name("secrets.move");
    fs::write(&gate, "unarmed")?;
    sync.start()?;
    sync.sign_in()?;
    let send = |command| call(&sync.profile(), command);
    let preview = send(Command::Preview {
        account: ACCOUNT,
        revision: send(Command::Snapshot)?.revision,
        config: format!(
            "download_limit_kib = 1048576\n[folders.{ACCOUNT}.pairs.films]\n\
             local={local:?}\nremote={remote}\nmode='download'\n"
        ),
    })?;
    send(Command::Apply {
        token: preview.folders.unwrap().preview.unwrap().token,
    })?;
    let current = || -> io::Result<bool> {
        let folders = send(Command::Snapshot)?.folders;
        Ok(folders.is_some_and(|f| {
            f.pairs
                .iter()
                .any(|p| p.name == "films" && p.state == Some(State::UpToDate))
        }))
    };
    wait("initial download", current)?;
    assert_eq!(fs::read(&before)?, original);
    let inode = before.metadata()?.ino();
    fs::write(&gate, inode.to_string())?;
    sync.lab.cloud.library(|l| l.rename(file, "after.mkv"))?;
    send(Command::Retry {
        account: ACCOUNT,
        name: "films".into(),
    })?;
    let trace = gate.with_extension("moving");
    wait("rename entry", || {
        Ok(fs::read(&trace).is_ok_and(|v| v == b">"))
    })?;
    if acknowledged {
        fs::write(gate.with_extension("release"), [])?;
        wait("recorded rename", || {
            Ok(fs::read(&trace)? == b">." && current()?)
        })?;
    }
    let filler = sync.home.path().join("filler");
    if full {
        use std::io::Write;
        let mut file = fs::File::create_new(&filler)?;
        let error = file.write_all(&vec![1; 4 << 20]).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
    } else {
        sync.kill()?;
    }
    let stop = sync.cli(&["stop"])?;
    assert_eq!(stop.code, Some(0), "{stop:?}");
    if full {
        sync.settles("Stop left the rename worker running", 0)?;
        assert_eq!(sync.profile().join("owner.lock").metadata()?.len(), 33);
    }
    let status = sync.cli(&["status"])?;
    if full {
        fs::remove_file(filler)?;
    }
    assert_eq!(status.code, Some(3), "{status:?}");
    assert_eq!(sync.cli(&["problems"])?, status);
    for command in ["status", "problems"] {
        let answer = sync.cli(&[command, "--json"])?;
        assert_eq!(answer.code, Some(3), "{answer:?}");
        let json: serde_json::Value = serde_json::from_str(&answer.out)?;
        assert_eq!(json["sync"], "stopped");
        assert_eq!(json["message"], status.out.trim_end());
    }
    assert!(sync.services()?.is_empty());
    let unchanged = if acknowledged { &after } else { &before };
    assert_eq!(unchanged.metadata()?.ino(), inode);
    assert_eq!(fs::read(unchanged)?, original);
    if acknowledged {
        assert_eq!(stop, done(STOPPED));
        assert_eq!(status, off(OFF));
    } else {
        // No owner can verify the account here. Even the file names are private.
        for text in [&status.out, &stop.out] {
            assert!(
                text.contains("file move") && text.contains("both names reserved"),
                "unreported move: {stop:?}, {status:?}"
            );
            assert!(!text.contains("before.mkv") && !text.contains("after.mkv"));
            assert!(
                !text.contains(local.to_str().unwrap()),
                "exposed the absolute path"
            );
        }
        fs::write(gate.with_extension("release"), [])?;
        sync.start()?;
        wait("the signed-in account cannot see the reserved pair", || {
            let snapshot = send(Command::Snapshot)?;
            Ok(snapshot.account == Some(ACCOUNT)
                && snapshot.folders.is_some_and(|folders| {
                    folders.pairs.iter().any(|p| {
                        p.name == "films" && p.state == Some(State::Waiting) && p.problems > 0
                    })
                }))
        })?;
        for args in [&["problems"][..], &["problems", "--json"]] {
            let running = sync.cli(args)?;
            assert_eq!(running.code, Some(0), "{running:?}");
            for name in ["films", "before.mkv", "after.mkv"] {
                assert!(running.out.contains(name), "{running:?}");
            }
            assert!(
                !running.out.contains(local.to_str().unwrap()),
                "{running:?}"
            );
        }
        assert!(send(Command::Stop)?.stopped);
        assert_eq!(sync.cli(&["status"])?, status);
        assert_eq!(sync.cli(&["problems"])?, status);
        let (listed, release) = sync.lab.cloud.hold_listing(0);
        let starting = sync.spawn(&["start"])?;
        listed
            .recv_timeout(std::time::Duration::from_secs(5))
            .map_err(io::Error::other)?;
        let during = [sync.cli(&["status"])?, sync.cli(&["problems"])?];
        drop(release);
        let started = starting.wait_with_output()?;
        assert!(started.status.success(), "{started:?}");
        for answer in during {
            assert_eq!(answer, status, "Start is still verifying the folders");
        }
        assert!(send(Command::Stop)?.stopped);
        assert_eq!(fs::read(&trace)?, b">", "replayed an unanswered rename");
        assert_eq!(fs::read(&before)?, original);
        sync.kill()?;
        assert_eq!(sync.cli(&["status"])?, status);
        sync.start()?;
        assert_eq!(sync.cli(&["stop"])?, stop);
        sync.settles("Stop left a service running", 0)?;
        // A broken reservation table cannot cancel Stop or prove the move finished.
        let db = rusqlite::Connection::open(sync.profile().join("runtime.sqlite"))
            .map_err(io::Error::other)?;
        db.execute_batch("DROP TABLE scheduled_moves")
            .map_err(io::Error::other)?;
        drop(db);
        let damaged = sync.cli(&["status"])?;
        assert_eq!(damaged.code, Some(3));
        assert!(damaged.out.contains("Sync is stopped"), "{damaged:?}");
        assert!(damaged.out.contains("could not check"), "{damaged:?}");
        assert!(sync.services()?.is_empty());
    }
    Ok(())
}

#[test]
fn a_verified_move_leaves_no_warning_after_stop() -> io::Result<()> {
    stopped_after_move(true, None)
}

#[test]
fn an_unanswered_move_stays_visible_after_stop_without_a_daemon() -> io::Result<()> {
    stopped_after_move(false, None)
}

#[test]
#[ignore = "needs SYNC_LAB_SMALL_DRIVE, an empty drive of 4 MiB"]
fn a_full_drive_stop_reports_an_unanswered_move_before_and_after_exit() -> io::Result<()> {
    let drive = std::env::var_os("SYNC_LAB_SMALL_DRIVE").ok_or(io::ErrorKind::NotFound)?;
    stopped_after_move(false, Some(tempfile::tempdir_in(drive)?))
}
