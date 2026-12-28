use super::*;

#[test]
fn a_returning_folder_waits_for_the_reversal_already_announced() -> io::Result<()> {
    reversal(Move::Inside)
}

#[test]
fn a_stage_survives_a_move_out_of_the_pair_and_back_before_retry() -> io::Result<()> {
    reversal(Move::Outside)
}

#[test]
fn a_stage_survives_when_only_its_missing_grandparent_announces_its_return() -> io::Result<()> {
    reversal(Move::Ancestor)
}

enum Move {
    Inside,
    Outside,
    Ancestor,
}

fn reversal(movement: Move) -> io::Result<()> {
    let outside = !matches!(movement, Move::Inside);
    let mut library = Library::new(31);
    let films = library.folder(0, "Films");
    let shows = library.folder(0, "Shows");
    let archive = library.folder(if outside { 0 } else { films }, "Archive");
    let (ancestor, parent, folder) = if matches!(movement, Move::Ancestor) {
        let a = library.folder(films, "A");
        (Some(a), library.folder(a, "B"), "A/B/")
    } else {
        (None, films, "")
    };
    let deleted_path = format!("{folder}deleted.mkv");
    let late_path = format!("{folder}late.mkv");
    let first = library.file(films, "first.mkv", 1000);
    let deleted = library.file(parent, "deleted.mkv", 1000);
    let stationary = library.file(films, "stationary.mkv", 1000);
    library.file(shows, "first.mkv", 1000);
    let case = Case::start(Lab::new(DAEMON, library)?, [films, shows])?;
    let local = &case.locals[0];
    let cloud = &case.lab.cloud;
    let original = fs::read(local.join("first.mkv"))?;
    let create = |id, parent| {
        let value = format!(r#"{{"id":{id},"parent_id":{parent}}}"#);
        cloud.tell(message("file_create", &value));
    };
    cloud.hold();
    let late = cloud.library(|library| library.file(parent, "late.mkv", 200_000));
    let expected = cloud.library(|library| library.bytes(late))?;
    create(late, parent);
    wait("no bytes in flight", || {
        let folders = case.daemon.call(Command::Snapshot)?.folders.unwrap();
        Ok(folders
            .pairs
            .iter()
            .filter(|pair| pair.remote == films)
            .any(|pair| pair.downloads.is_some_and(|d| d.received > 0)))
    })?;
    let stages: Vec<_> = fs::read_dir(case.lab.profile())?
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "stage"))
        .collect();
    let [stage] = stages.as_slice() else {
        panic!("expected one unfinished download: {stages:?}");
    };
    let partial = fs::read(stage)?;
    assert!(!partial.is_empty() && partial.len() < expected.len());
    assert!(expected.starts_with(&partial));
    let moved = ancestor.map_or_else(|| vec![first, late, deleted], |a| vec![a]);
    let move_files = |from, to| -> io::Result<()> {
        for &id in &moved {
            cloud.library(|library| library.move_to(id, to))?;
        }
        for &id in &moved {
            let value = format!(r#"{{"id":{id},"parent_id":{to},"old_parent_id":{from}}}"#);
            cloud.tell(message("file_move", &value));
        }
        Ok(())
    };
    case.lab.hold(local, 0)?;
    let (listed, release) = cloud.hold_listing(films);
    move_files(films, archive)?;
    let deadline = Duration::from_secs(10);
    listed.recv_timeout(deadline).map_err(io::Error::other)?;
    // The gap after a hinted listing is at least ten times its duration. Leave room
    // for the one-second open timeout and the first comparison retry.
    thread::sleep(Duration::from_millis(600));
    drop(release);
    comparison_failed(&case)?;
    let (refresh, resume) = cloud.hold_listing(films);
    move_files(archive, films)?;
    // Keep the outside case free of hints about IDs still in the catalog.
    // The stationary file is eligible for a removal in both listings.
    if !outside {
        cloud.tell(message("file_update", &format!(r#"{{"id":{stationary}}}"#)));
    }
    heard(&case)?;
    // The user really deleted this file. Status can reflect that as soon as
    // Sync scans the folder, before the journal commits the removal.
    fs::remove_file(local.join(&deleted_path))?;
    if !outside {
        fs::remove_file(local.join("stationary.mkv"))?;
    }
    cloud.release();
    case.lab.release()?;
    create(case.add(1, "healthy.mkv"), shows);
    case.arrives(1, "healthy.mkv")?;
    refresh.recv_timeout(deadline).map_err(io::Error::other)?;
    let journal = rusqlite::Connection::open_with_flags(
        case.lab.profile().join("runtime.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(io::Error::other)?;
    let removals = || -> io::Result<u64> {
        journal
            .query_row(
                "SELECT count(*) FROM operations
                 WHERE json_extract(CAST(data AS TEXT), '$.mapping.id') IN (?1, ?2)
                 AND json_type(CAST(data AS TEXT), '$.outcome.Removed') IS NOT NULL",
                [deleted, stationary],
                |row| row.get(0),
            )
            .map_err(io::Error::other)
    };
    let before = (
        local.join("first.mkv").try_exists()?,
        local.join("Archive/first.mkv").try_exists()?,
        stage.try_exists()? && fs::read(stage)? == expected,
        removals()?,
    );
    drop(resume);
    case.arrives(0, &late_path)?;
    case.arrives(0, "first.mkv")?;
    assert_eq!(fs::read(local.join("first.mkv"))?, original);
    assert_eq!(fs::read(local.join(&late_path))?, expected);
    let count = if outside { 1 } else { 2 };
    wait("local deletions were never counted", || {
        let folders = case.daemon.call(Command::Snapshot)?.folders.unwrap();
        let pair = folders.pairs.iter().find(|p| p.remote == films).unwrap();
        Ok(pair.files.unwrap().deleted == count)
    })?;
    // Only read the journal while the owner is blocked on the listing or stopped.
    case.daemon.call(Command::Stop)?;
    assert_eq!(removals()?, count);
    assert!(!local.join(&deleted_path).try_exists()?);
    assert_eq!(local.join("stationary.mkv").try_exists()?, outside);
    let path = format!("/files/{late}/download");
    let requests = cloud.take_requests();
    let downloads = requests.iter().filter(|line| line.contains(&path)).count();
    assert_eq!(
        (before, downloads),
        ((true, false, true, 0), 1),
        "(original, moved, stage, deleted), download requests"
    );
    Ok(())
}

// The pong follows the messages even if the batch is still collecting.
fn heard(case: &Case) -> io::Result<()> {
    let (sent, heard) = std::sync::mpsc::channel();
    case.lab.cloud.tell(Frame::Barrier(sent));
    heard.recv_timeout(QUIET).map_err(io::Error::other)
}

fn comparison_failed(case: &Case) -> io::Result<()> {
    // A status read can encounter the same blocked open. Only the failed
    // comparison schedules a short retry instead of the hourly check.
    wait("comparison did not wait for the drive", || {
        let snapshot = case.daemon.call(Command::Problems { account: ACCOUNT })?;
        let problems = snapshot.folders.unwrap().problems.unwrap().items;
        Ok(problems.iter().any(|p| {
            p.text.contains(sync_client::NOT_OPEN)
                && p.again
                    .is_some_and(|at| at < std::time::SystemTime::now() + QUIET)
        }))
    })
}

#[test]
fn updates_during_each_listing_let_another_file_in_the_returning_pair_arrive() -> io::Result<()> {
    let case = Case::new()?;
    let cloud = &case.lab.cloud;
    let films = case.remotes[0];
    let first = cloud.library(|library| library.tree(films)[Path::new("first.mkv")]);
    let update = || cloud.tell(message("file_update", &format!(r#"{{"id":{first}}}"#)));
    case.lab.hold(&case.locals[0], 0)?;
    let other = case.add(0, "other.mkv");
    let (listed, release) = cloud.hold_listing(films);
    update();
    listed.recv_timeout(QUIET * 5).map_err(io::Error::other)?;
    drop(release);
    comparison_failed(&case)?;
    let mut listing = cloud.hold_listing(films);
    update();
    for round in 0..3 {
        let (listed, release) = listing;
        listed.recv_timeout(QUIET * 5).map_err(io::Error::other)?;
        update();
        heard(&case)?;
        if round == 0 {
            case.lab.release()?;
        }
        listing = cloud.hold_listing(films);
        drop(release);
    }
    listing
        .0
        .recv_timeout(QUIET * 5)
        .map_err(io::Error::other)?;
    let path = case.locals[0].join("other.mkv");
    assert!(path.try_exists()?, "a busy sibling starved the download");
    assert_eq!(
        fs::read(path)?,
        cloud.library(|library| library.bytes(other))?
    );
    Ok(())
}
