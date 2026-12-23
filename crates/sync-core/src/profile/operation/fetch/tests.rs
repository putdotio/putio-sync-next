use super::super::stage::{REQUEST, paired, prepared};
use super::super::{Goal, Outcome, Retry};
use super::{Fetch, Source, Started};
use crate::folders::Catalog;
use crate::profile::{Profile, Rescan};
use std::io::{self, Write};
use std::sync::mpsc;
use std::time::SystemTime;

fn start(profile: &mut Profile, catalog: &Catalog) -> io::Result<Fetch> {
    let read = || Source::new(catalog.clone(), Default::default());
    let now = SystemTime::now();
    match profile.start_fetch(7, REQUEST, now, read, |_| Ok(()))? {
        Started::Fetch(fetch) => Ok(fetch),
        Started::Settled(op) => panic!("nothing to fetch: {:?}", op.outcome),
    }
}

#[test]
fn a_download_runs_on_another_thread_while_the_profile_works() -> io::Result<()> {
    let (_dir, base, mut profile, catalog) = prepared(b"abc")?;
    let read = || Source::new(catalog.clone(), Default::default());
    let fetch = start(&mut profile, &catalog)?;
    let (begun, wait) = mpsc::channel();
    let (go, hold) = mpsc::channel::<()>();
    let worker = std::thread::spawn(move || {
        fetch.run(|_, offset, stage| {
            assert_eq!(offset, 0);
            stage.write_all(b"a")?;
            begun.send(()).map_err(io::Error::other)?;
            hold.recv().map_err(io::Error::other)?;
            stage.write_all(b"bc")
        })
    });
    wait.recv().map_err(io::Error::other)?;

    assert!(!profile.plan(&catalog, "films")?.is_empty());
    let busy = start(&mut profile, &catalog).err().map(|e| e.kind());
    assert_eq!(busy, Some(io::ErrorKind::WouldBlock));
    let cancel = profile.cancel(7, REQUEST, read, |_| Ok(()));
    assert_eq!(cancel.unwrap_err().kind(), io::ErrorKind::WouldBlock);
    let saved = profile.operation(7, REQUEST)?;
    assert!(matches!(saved.outcome, Outcome::Allocated(_)));

    go.send(()).map_err(io::Error::other)?;
    let fetched = worker.join().expect("worker");
    let now = SystemTime::now();
    let staged = profile.finish_fetch(fetched, now, |_| Ok(()))?;
    assert!(matches!(staged.outcome, Outcome::Staged(_)));
    profile.advance(7, REQUEST, Goal::Verify, now, read, |_| Ok(()))?;
    profile.advance(7, REQUEST, Goal::Commit, now, read, |_| Ok(()))?;
    assert_eq!(std::fs::read(base.join("films/fixture.bin"))?, b"abc");
    Ok(())
}

#[test]
fn a_lost_worker_releases_its_download() -> io::Result<()> {
    let (_dir, _base, mut profile, catalog) = prepared(b"abc")?;
    let fetch = start(&mut profile, &catalog)?;
    let worker = std::thread::spawn(move || {
        let _ = fetch.run(|_, _, stage| {
            stage.write_all(b"ab")?;
            panic!("lost");
        });
    });
    assert!(worker.join().is_err());
    let mut offset = None;
    let fetched = start(&mut profile, &catalog)?.run(|_, saved, stage| {
        offset = Some(saved);
        stage.write_all(b"c")
    });
    let staged = profile.finish_fetch(fetched, SystemTime::now(), |_| Ok(()))?;
    assert_eq!(offset, Some(2));
    assert!(matches!(staged.outcome, Outcome::Staged(_)));
    Ok(())
}

#[test]
fn a_lost_connection_waits_from_the_end_of_the_download() -> io::Result<()> {
    let (_dir, _base, mut profile, catalog) = prepared(b"abc")?;
    let fetched = start(&mut profile, &catalog)?.run(|_, _, stage| {
        stage.write_all(b"a")?;
        Err(Retry::stream_error(io::ErrorKind::ConnectionReset.into()))
    });
    let end = SystemTime::now() + std::time::Duration::from_secs(3600);
    assert!(profile.finish_fetch(fetched, end, |_| Ok(())).is_err());
    let retry = profile.operation(7, REQUEST)?.retry.expect("a retry");
    assert_eq!(retry.attempts, 1);
    assert!(retry.after > end);
    Ok(())
}

#[test]
fn a_late_result_never_revives_a_cancelled_download() -> io::Result<()> {
    let (_dir, base, mut profile, catalog) = prepared(b"abc")?;
    let fetched = start(&mut profile, &catalog)?.run(|_, _, stage| stage.write_all(b"abc"));
    let mut cancelled = profile.operation(7, REQUEST)?;
    cancelled.outcome = Outcome::Cancelled;
    profile.journal.save(&cancelled, |_| Ok(()))?;
    let result = profile.finish_fetch(fetched, SystemTime::now(), |_| Ok(()));
    assert!(result.is_err());
    assert_eq!(profile.operation(7, REQUEST)?, cancelled);
    assert!(!base.join("films/fixture.bin").try_exists()?);
    Ok(())
}

#[test]
fn a_worker_keeps_the_profile_locked_until_it_ends() -> io::Result<()> {
    let (_dir, base, mut profile, catalog) = prepared(b"abc")?;
    let root = base.join("profile");
    let fetch = start(&mut profile, &catalog)?;
    drop(profile);
    assert!(Profile::open(&root).is_err());
    let fetched = fetch.run(|_, _, stage| stage.write_all(b"abc"));
    assert!(Profile::open(&root).is_err());
    drop(fetched);
    Profile::open(&root)?;
    Ok(())
}

#[test]
fn a_running_download_is_neither_resumed_nor_scanned_again() -> io::Result<()> {
    let (_dir, _base, mut profile, catalog) = paired(b"abc")?;
    let read = || Source::new(catalog.clone(), Default::default());
    let now = SystemTime::now();
    let revision = profile.current()?.0;
    let scan = || Rescan {
        account: 7,
        revision,
        pair: "films",
        now,
    };
    let cut = |_: &_, _, stage: &mut super::Stage<'_>| {
        stage.write_all(b"a")?;
        Err(io::ErrorKind::Interrupted.into())
    };
    assert!(profile.rescan_with(scan(), read, cut, |_| Ok(())).is_err());
    let interrupted = profile.interrupted_streams(7)?;
    let [request] = interrupted.as_slice() else {
        panic!("one interrupted download, not {interrupted:?}");
    };
    let started = profile.start_fetch(7, request, now, read, |_| Ok(()))?;
    assert!(matches!(started, Started::Fetch(_)));
    assert!(profile.interrupted_streams(7)?.is_empty());
    let again = profile.rescan_with(scan(), read, |_, _, _| panic!("twice"), |_| Ok(()))?;
    assert!(again.is_none());
    drop(started);
    assert_eq!(profile.interrupted_streams(7)?, interrupted);
    Ok(())
}
