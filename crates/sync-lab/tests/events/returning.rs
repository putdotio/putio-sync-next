use super::*;

#[test]
fn a_returning_folder_waits_for_the_reversal_already_announced() -> io::Result<()> {
    let mut library = Library::new(31);
    let films = library.folder(0, "Films");
    let shows = library.folder(0, "Shows");
    let archive = library.folder(films, "Archive");
    let first = library.file(films, "first.mkv", 1000);
    let deleted = library.file(films, "deleted.mkv", 1000);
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
    let late = cloud.library(|library| library.file(films, "late.mkv", 200_000));
    create(late, films);
    wait("no bytes in flight", || {
        let folders = case.daemon.call(Command::Snapshot)?.folders.unwrap();
        Ok(folders
            .pairs
            .iter()
            .any(|pair| pair.downloads.as_ref().is_some_and(|d| d.received > 0)))
    })?;
    let stage = fs::read_dir(case.lab.profile())?
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "stage"))
        .expect("the only unfinished download");
    let move_files = |from, to| -> io::Result<()> {
        for id in [first, late, deleted] {
            cloud.library(|library| library.move_to(id, to))?;
        }
        for id in [first, late, deleted] {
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
    wait("comparison did not wait for the drive", || {
        let snapshot = case.daemon.call(Command::Problems { account: ACCOUNT })?;
        let problems = snapshot.folders.unwrap().problems.unwrap().items;
        Ok(problems
            .iter()
            .any(|p| p.text.contains(sync_client::NOT_OPEN)))
    })?;
    let (refresh, resume) = cloud.hold_listing(films);
    move_files(archive, films)?;
    let (sent, heard) = std::sync::mpsc::channel();
    cloud.tell(Frame::Barrier(sent));
    heard.recv_timeout(QUIET).map_err(io::Error::other)?;
    fs::remove_file(local.join("deleted.mkv"))?;
    cloud.release();
    case.lab.release()?;
    create(case.add(1, "healthy.mkv"), shows);
    case.arrives(1, "healthy.mkv")?;
    refresh.recv_timeout(deadline).map_err(io::Error::other)?;
    let folders = case.daemon.call(Command::Snapshot)?.folders.unwrap();
    let deleted: u64 = folders
        .pairs
        .iter()
        .filter_map(|p| p.files)
        .map(|f| f.deleted)
        .sum();
    let before = (
        local.join("first.mkv").try_exists()?,
        local.join("Archive/first.mkv").try_exists()?,
        stage.try_exists()?,
        deleted,
    );
    drop(resume);
    case.arrives(0, "late.mkv")?;
    case.arrives(0, "first.mkv")?;
    assert_eq!(fs::read(local.join("first.mkv"))?, original);
    assert_eq!(
        fs::read(local.join("late.mkv"))?,
        cloud.library(|l| l.bytes(late))?
    );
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
