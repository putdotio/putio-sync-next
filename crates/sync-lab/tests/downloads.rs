#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Action, Command, State};
use sync_lab::{ACCOUNT, Cloud, Daemon, Fault, Lab, Library, Link};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const EVERY: Duration = Duration::from_millis(400);
const HOUR: Duration = Duration::from_secs(3600);

type Files = BTreeMap<PathBuf, Vec<u8>>;

#[path = "downloads/hidden.rs"]
mod hidden;

struct Case {
    lab: Lab,
    local: PathBuf,
    remote: u64,
}

impl Case {
    fn new(
        at_once: usize,
        every: Duration,
        fill: impl FnOnce(&mut Library, u64),
    ) -> io::Result<Self> {
        let mut library = Library::new(19);
        let remote = library.folder(0, "Films");
        fill(&mut library, remote);
        let mut lab = Lab::new(DAEMON, library)?;
        lab.downloads = Some((at_once, every));
        let local = lab.local("films")?;
        Ok(Self { lab, local, remote })
    }

    fn start(&self) -> io::Result<Daemon> {
        self.lab.headless(&self.lab.cloud.token())
    }

    fn pair(&self) -> io::Result<Daemon> {
        let daemon = self.start()?;
        daemon.pair("films", &self.local, self.remote)?;
        Ok(daemon)
    }

    /// Let the daemon look at put.io now.
    fn check(&self, daemon: &Daemon) -> io::Result<()> {
        let name = "films".into();
        let account = ACCOUNT;
        daemon.call(Command::Retry { account, name }).map(drop)
    }

    fn two_pairs(&self, other: u64) -> io::Result<Daemon> {
        self.limited_pair(1_048_576, other)
    }

    /// Pair `Films` with its own limit, and a second folder.
    fn limited_pair(&self, kib: u32, other: u64) -> io::Result<Daemon> {
        let daemon = self.start()?;
        let second = self.lab.local("other")?;
        let config = format!(
            "download_limit_kib = 1048576\n\
         [folders.{ACCOUNT}.pairs.films]\nlocal = {:?}\nremote = {}\nmode = 'download'\ndownload_limit_kib = {kib}\n\
         [folders.{ACCOUNT}.pairs.other]\nlocal = {second:?}\nremote = {other}\nmode = 'download'\n",
            self.local, self.remote
        );
        let revision = daemon.call(Command::Snapshot)?.revision;
        let preview = daemon.call(Command::Preview {
            account: ACCOUNT,
            revision,
            config,
        })?;
        let preview = preview.folders.and_then(|folders| folders.preview);
        let token = preview.ok_or(io::ErrorKind::NotFound)?.token;
        daemon.call(Command::Apply { token })?;
        Ok(daemon)
    }

    fn listed(&self) -> io::Result<Files> {
        self.lab.cloud.library(|library| {
            let files = library.tree(self.remote).into_iter();
            let files = files.filter_map(|(path, id)| Some((path, library.bytes(id).ok()?)));
            Ok(files.collect())
        })
    }

    fn wait(&self, what: &str, done: impl Fn(&Files) -> io::Result<bool>) -> io::Result<()> {
        let (mut last, mut deadline) = (0, Instant::now() + Duration::from_secs(40));
        loop {
            let found = match files(&self.local) {
                Ok(found) => found,
                // A move between read_dir and read invalidates the whole observation.
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound
                        && self.local.is_dir()
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
                Err(error) => return Err(error),
            };
            if found.len() != last {
                (last, deadline) = (found.len(), Instant::now() + Duration::from_secs(40));
            }
            if done(&found)? {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(io::Error::other(format!("{what}: {} files", found.len())));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until file bytes are on their way. `false` when every file arrived before that.
    fn receiving(&self) -> io::Result<bool> {
        let (listed, deadline) = (self.listed()?, Instant::now() + Duration::from_secs(20));
        self.lab.cloud.take_requests();
        while sent(&self.lab.cloud).is_empty() {
            if files(&self.local)? == listed {
                return Ok(false);
            }
            assert!(Instant::now() < deadline, "no download started");
            thread::sleep(Duration::from_millis(5));
        }
        Ok(true)
    }

    fn synced_except(&self, name: &str) -> io::Result<()> {
        let mut listed = self.listed()?;
        listed.remove(Path::new(name));
        self.wait("not synced", |found| Ok(*found == listed))
    }

    /// Wait until the daemon has looked at everything and has nothing left to do.
    fn finished(&self, daemon: &Daemon) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let status = daemon.call(Command::Snapshot)?;
            let mut pairs = status.folders.iter().flat_map(|folders| &folders.pairs);
            let done = |pair: &sync_client::Pair| {
                pair.downloads.is_none() && pair.state == Some(State::UpToDate)
            };
            if status.warning.is_none() && pairs.all(done) {
                return Ok(());
            }
            assert!(Instant::now() < deadline, "{status:?}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn synced(&self) -> io::Result<()> {
        let listed = self.listed()?;
        self.wait("not synced", |found| Ok(*found == listed))
            .map_err(|error| {
                let found = files(&self.local).unwrap_or_default();
                let missing = listed.keys().filter(|path| !found.contains_key(*path));
                io::Error::other(format!(
                    "{error}, missing {:?}",
                    missing.take(5).collect::<Vec<_>>()
                ))
            })
    }
}

/// Every visible file below `root`. A partial or private file fails the comparison.
fn files(root: &Path) -> io::Result<Files> {
    let (mut found, mut pending) = (Files::new(), vec![root.to_owned()]);
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let (name, path) = (entry.file_name(), entry.path());
            if name.to_string_lossy().starts_with(".putio-sync") {
                continue;
            }
            if entry.file_type()?.is_dir() {
                pending.push(path);
            } else {
                let name = path.strip_prefix(root).map_err(io::Error::other)?;
                found.insert(name.to_owned(), fs::read(&path)?);
            }
        }
    }
    Ok(found)
}

fn sent(cloud: &Cloud) -> Vec<String> {
    let mut requests = cloud.take_requests();
    requests.retain(|line| line.starts_with("GET https://s1.put.io/"));
    requests
}

#[test]
fn an_interrupted_cancellation_checks_only_its_stage_while_other_files_arrive() -> io::Result<()> {
    use sync_core::folders::{Catalog, Entry, FileId};
    use sync_core::profile::{Boundary, Goal, Profile, Source};
    use sync_lab::installed::wait;

    let mut id = 0;
    let case = Case::new(2, HOUR, |library, remote| {
        id = library.file(remote, "film", 64_000);
    })?;
    let bytes = case.lab.cloud.library(|library| library.bytes(id))?;
    let root = case.lab.profile();
    let remote = FileId::new(case.remote);
    let entries = [
        Entry {
            id: remote,
            parent: FileId::ROOT,
            name: "Films".into(),
            directory: true,
            version: None,
        },
        Entry {
            id: FileId::new(id),
            parent: remote,
            name: "film".into(),
            directory: false,
            version: None,
        },
    ];
    // Leave the exact journal and file that survive a kill after Cancel was saved.
    let catalog = Catalog::new(ACCOUNT, entries)?.with_complete_trees(&[remote])?;
    let source = Source::new(catalog, [(id, bytes.clone())].into())?;
    let mut profile = Profile::open(&root)?;
    let (revision, limit) = profile.current()?;
    let config = format!(
        "download_limit_kib = {limit}\n[folders.{ACCOUNT}.pairs.films]\nlocal = {:?}\nremote = {}\nmode = 'download'\n",
        case.local, case.remote
    );
    let token = profile
        .preview(&source.catalog, revision, config)?
        .token
        .clone();
    profile.apply(&source.catalog, &token, |_| Ok(()))?;
    let request = profile
        .request_download(&source, "films", id, |_| Ok(()))?
        .unwrap();
    let read = || Ok(source.clone());
    profile.advance(ACCOUNT, &request, Goal::Stage, profile.now(), read, |_| {
        Ok(())
    })?;
    let crash = profile.cancel(ACCOUNT, &request, read, |at| match at {
        Boundary::CleanupPending => Err(io::ErrorKind::Interrupted.into()),
        _ => Ok(()),
    });
    assert_eq!(crash.unwrap_err().kind(), io::ErrorKind::Interrupted);
    drop(profile);

    let stage = root.join(format!("{request}.stage"));
    let meta = stage.metadata()?;
    let gate = root.with_file_name("secrets.read");
    fs::write(&gate, format!("{}:{}", meta.dev(), meta.ino()))?;
    let moving = gate.with_extension("move");
    fs::write(&moving, "unarmed")?;
    let sibling = case
        .lab
        .cloud
        .library(|library| library.file(case.remote, "sibling", 1024));
    let daemon = case.start()?;
    wait("recovery reading the stage", || {
        gate.with_extension("reading").try_exists()
    })?;
    wait("sibling during cancellation", || {
        case.local.join("sibling").try_exists()
    })?;
    let status = || -> io::Result<_> {
        let folders = daemon.call(Command::Snapshot)?.folders.unwrap();
        assert!(
            folders
                .activity
                .iter()
                .all(|row| row.path != Path::new("film"))
        );
        Ok(folders.pairs[0].files)
    };
    assert_eq!(status()?.unwrap().checking, 1);
    assert_eq!(fs::read(&stage)?, bytes);
    // A pending move temporarily clears the tally. Even then a private read
    // must never contribute to running downloads or their byte counts.
    let inode = case.local.join("sibling").metadata()?.ino();
    fs::write(&moving, inode.to_string())?;
    case.lab
        .cloud
        .library(|library| library.rename(sibling, "moved"))?;
    case.check(&daemon)?;
    wait("sibling rename", || {
        moving.with_extension("submitted").try_exists()
    })?;
    let during = daemon.call(Command::Snapshot)?.folders.unwrap();
    assert_eq!(during.pairs[0].downloads, None);
    fs::write(moving.with_extension("release"), [])?;
    wait("sibling moved", || case.local.join("moved").try_exists())?;
    fs::remove_file(gate)?;
    wait("cancelled file available for Restore", || {
        Ok(status()?.is_some_and(|f| f.deleted == 1 && f.here == 1))
    })?;
    assert!(!stage.try_exists()?);
    assert!(!case.local.join("film").try_exists()?);
    assert_eq!(sent(&case.lab.cloud).len(), 1);
    daemon.kill()?;
    let daemon = case.start()?;
    let plan = daemon.settled_plan("films")?;
    assert_eq!(
        (plan.len(), plan[0].action, plan[0].remote),
        (1, Action::Deleted, Some(id))
    );
    daemon.call(Command::RestoreDeleted {
        account: ACCOUNT,
        name: "films".into(),
        remote: id,
    })?;
    case.synced()?;
    assert_eq!(fs::read(case.local.join("film"))?, bytes);
    assert_eq!(sent(&case.lab.cloud).len(), 1);
    Ok(())
}

#[test]
fn a_new_folder_pair_downloads_every_file_once_and_follows_put_io() -> io::Result<()> {
    let case = Case::new(4, EVERY, |library, remote| library.grow(remote, 20, 120))?;
    let daemon = case.pair()?;
    case.synced()?;
    let filled = case
        .listed()?
        .values()
        .filter(|bytes| !bytes.is_empty())
        .count();
    assert_eq!(sent(&case.lab.cloud).len(), filled);
    assert_eq!(daemon.plan("films")?.len(), 0);

    let (removed, _) = case.listed()?.pop_first().ok_or(io::ErrorKind::NotFound)?;
    fs::remove_file(case.local.join(&removed))?;
    let mine = case.local.join("mine.txt");
    fs::write(&mine, "mine")?;
    case.lab.cloud.library(|library| {
        let folder = library.folder(case.remote, "New");
        library.file(folder, "new.mkv", 70_000);
        library.file(case.remote, "mine.txt", 4);
    });
    let mut expected = case.listed()?;
    expected.remove(&removed);
    expected.insert("mine.txt".into(), b"mine".to_vec());
    case.wait("no new file", |found| Ok(*found == expected))?;
    thread::sleep(3 * EVERY);
    assert_eq!(files(&case.local)?, expected);
    assert_eq!(sent(&case.lab.cloud).len(), 1);
    Ok(())
}

/// Without a new ID the bytes of one file change, which no known put.io call does.
#[test]
fn a_new_version_replaces_the_old_file_and_returns_a_deleted_one() -> io::Result<()> {
    for new_id in [true, false] {
        let mut ids = Vec::new();
        let case = Case::new(2, HOUR, |library, remote| {
            ids = ["changed.mkv", "deleted.mkv", "same.mkv"]
                .map(|name| library.file(remote, name, 70_000))
                .to_vec();
        })?;
        let daemon = case.pair()?;
        case.synced()?;
        sent(&case.lab.cloud);
        fs::remove_file(case.local.join("deleted.mkv"))?;
        case.lab.cloud.library(|library| {
            for (id, size) in [(ids[0], 80_000), (ids[1], 70_000)] {
                if new_id {
                    library.overwrite(id, size)?;
                } else {
                    library.rewrite(id, size)?;
                }
            }
            io::Result::Ok(())
        })?;
        case.check(&daemon)?;
        case.synced()?;
        assert_eq!(sent(&case.lab.cloud).len(), 2);
        assert_eq!(daemon.plan("films")?.len(), 0);
    }
    Ok(())
}

#[test]
fn a_replaced_folder_downloads_only_new_bytes() -> io::Result<()> {
    let (mut folder, mut changed) = (0, 0);
    let case = Case::new(2, HOUR, |library, remote| {
        folder = library.folder(remote, "Show");
        for name in ["edited.mkv", "deleted.mkv", "same.mkv"] {
            library.file(folder, name, 70_000);
        }
        changed = library.file(folder, "changed.mkv", 70_000);
        library.file(remote, "file.mkv", 70_000);
    })?;
    let daemon = case.pair()?;
    case.synced()?;
    sent(&case.lab.cloud);
    let show = case.local.join("Show");
    fs::write(show.join("edited.mkv"), "mine")?;
    fs::remove_file(show.join("deleted.mkv"))?;
    let before = files(&case.local)?;
    let library = &case.lab.cloud;
    library.library(|library| library.move_to(folder, 0))?;
    case.check(&daemon)?;
    thread::sleep(Duration::from_secs(1));
    assert_eq!(files(&case.local)?, before);
    let daemon = {
        daemon.kill()?;
        case.start()?
    };
    library.library(|library| {
        library.overwrite(changed, 80_000)?;
        library.renew(folder)?;
        let items = library.items(0).into_iter();
        let mut copies = items.filter(|item| item.folder && item.name == "Show");
        let copy = copies.next().ok_or(io::ErrorKind::NotFound)?.id;
        library.move_to(copy, case.remote)
    })?;
    case.check(&daemon)?;
    let mut expected = case.listed()?;
    expected.remove(Path::new("Show/deleted.mkv"));
    expected.insert("Show/edited.mkv".into(), b"mine".to_vec());
    case.wait("no new version", |found| Ok(*found == expected))?;
    let plan = daemon.settled_plan("films")?;
    let actions: Vec<_> = plan.iter().map(|item| item.action).collect();
    let deleted = [Action::DeletedInside, Action::Deleted];
    assert_eq!(actions, [&[Action::Conflict][..], &deleted].concat());
    assert_eq!(sent(&case.lab.cloud).len(), 1);
    Ok(())
}

/// A locked folder stops the update after its claim is saved, as a crash there does.
#[test]
fn an_interrupted_update_ends_after_a_restart_and_the_other_files_follow() -> io::Result<()> {
    let case = Case::new(1, HOUR, |library, remote| {
        let show = library.folder(remote, "Show");
        library.file(show, "film.mkv", 70_000);
    })?;
    let show = case.local.join("Show");
    let access = |mode| fs::set_permissions(&show, PermissionsExt::from_mode(mode));
    case.lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(50),
    });
    let daemon = case.pair()?;
    assert!(case.receiving()?);
    access(0o555)?;
    let deadline = Instant::now() + Duration::from_secs(40);
    while daemon.call(Command::Snapshot)?.warning.is_none() {
        assert!(Instant::now() < deadline, "no failure");
        thread::sleep(Duration::from_millis(10));
    }
    daemon.kill()?;
    access(0o755)?;
    let film = case.listed()?;
    case.lab.cloud.library(|library| {
        library.file(case.remote, "other.mkv", 70_000);
    });
    case.lab.cloud.set_link(Link::default());
    sent(&case.lab.cloud);
    let daemon = case.start()?;
    let listed = case.listed()?;
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut finished = false;
    while !finished {
        let status = daemon.call(Command::Snapshot)?;
        let mut pairs = status.folders.iter().flat_map(|folders| &folders.pairs);
        finished = status.warning.is_none() && pairs.all(|pair| pair.downloads.is_none());
        assert!(Instant::now() < deadline, "{:?}", status.warning);
    }
    let found = files(&case.local)?;
    assert!(film.keys().all(|path| found.contains_key(path)), "no undo");
    assert!(found == listed, "status looks finished too early");
    assert_eq!(sent(&case.lab.cloud).len(), 1);
    Ok(())
}

/// The old file is moved as a crash between the two moves leaves it. put.io then refuses the
/// listing, so no worker can start.
#[test]
fn an_old_file_returns_after_a_restart_while_the_folder_is_gone_from_put_io() -> io::Result<()> {
    let (mut show, mut film) = (0, 0);
    let case = Case::new(1, HOUR, |library, remote| {
        show = library.folder(remote, "Show");
        film = library.file(show, "film.mkv", 70_000);
    })?;
    let daemon = case.pair()?;
    case.synced()?;
    let old = case.listed()?;
    let folder = case.local.join("Show");
    let access = |mode| fs::set_permissions(&folder, PermissionsExt::from_mode(mode));
    case.lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(50),
    });
    case.lab
        .cloud
        .library(|library| library.overwrite(film, 80_000))?;
    case.check(&daemon)?;
    assert!(case.receiving()?);
    access(0o555)?;
    let deadline = Instant::now() + Duration::from_secs(40);
    while daemon.call(Command::Snapshot)?.warning.is_none() {
        assert!(Instant::now() < deadline, "no failure");
        thread::sleep(Duration::from_millis(10));
    }
    daemon.kill()?;
    access(0o755)?;
    let stage = stage(&case.lab.profile())?.ok_or(io::ErrorKind::NotFound)?;
    fs::rename(folder.join("film.mkv"), stage.with_extension("previous"))?;
    case.lab
        .cloud
        .library(|library| library.remove(case.remote))?;
    let _daemon = case.start()?;
    case.wait("the old file is away", |found| Ok(*found == old))
}

fn stage(root: &Path) -> io::Result<Option<PathBuf>> {
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|end| end == "stage") {
                return Ok(Some(path));
            }
        }
    }
    Ok(None)
}

/// The file is overwritten again and again while the daemon is killed. The folder never holds a
/// second name, and every file in it is a whole version.
#[test]
fn a_file_overwritten_during_its_update_survives_kills() -> io::Result<()> {
    const SIZE: u64 = 1_500_000;
    let mut id = 0;
    let case = Case::new(2, HOUR, |library, remote| {
        id = library.file(remote, "film.mkv", SIZE);
    })?;
    let mut daemon = case.pair()?;
    case.synced()?;
    let name = PathBuf::from("film.mkv");
    let mut versions = vec![case.listed()?];
    let whole = |versions: &[Files]| -> io::Result<()> {
        let found = files(&case.local)?;
        assert!(found.is_empty() || versions.contains(&found), "{found:?}");
        Ok(())
    };
    case.lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(4),
    });
    for round in 0..6 {
        id = case
            .lab
            .cloud
            .library(|library| library.overwrite(id, SIZE))?;
        versions.push(case.listed()?);
        case.check(&daemon)?;
        assert!(case.receiving()?);
        thread::sleep(Duration::from_millis(41 * round));
        whole(&versions)?;
        daemon.kill()?;
        whole(&versions)?;
        daemon = case.start()?;
    }
    case.lab.cloud.set_link(Link::default());
    case.synced()?;
    assert_eq!(files(&case.local)?.keys().collect::<Vec<_>>(), [&name]);
    assert_eq!(daemon.settled_plan("films")?.len(), 0);
    Ok(())
}

/// New IDs are recorded in turns, so commands and other downloads do not wait for all of them.
/// `RENEW_COUNT` changes the number of files for a measurement.
#[test]
fn many_new_ids_leave_time_for_commands_and_other_downloads() -> io::Result<()> {
    let count = std::env::var("RENEW_COUNT").ok();
    let count = count.map_or(Ok(300), |text| text.parse::<u64>());
    let count = count.map_err(io::Error::other)?;
    let (mut show, mut second) = (0, 0);
    let case = Case::new(4, HOUR, |library, remote| {
        show = library.folder(remote, "Show");
        for index in 0..count {
            library.file(show, format!("Episode {index:04}.mkv"), 10);
        }
        second = library.folder(0, "Other");
    })?;
    let daemon = case.two_pairs(second)?;
    case.synced()?;
    let settled = |daemon: &Daemon| daemon.settled_plan("films").map(|plan| plan.is_empty());
    while !settled(&daemon)? {
        thread::sleep(Duration::from_millis(100));
    }
    case.lab.cloud.library(|library| {
        library.file(second, "new.mkv", 10);
        library.renew(show)
    })?;
    sent(&case.lab.cloud);
    let cursor = daemon.call(Command::Snapshot)?.cursor;
    let start = Instant::now();
    for name in ["films", "other"] {
        let (account, name) = (ACCOUNT, name.into());
        daemon.call(Command::Retry { account, name })?;
    }
    let (mut longest, mut started, mut steps) = (Duration::ZERO, None, 0);
    while steps < count || started.is_none() {
        let call = Instant::now();
        steps = daemon.call(Command::Snapshot)?.cursor - cursor;
        longest = longest.max(call.elapsed());
        if started.is_none() && !sent(&case.lab.cloud).is_empty() {
            started = Some((start.elapsed(), steps));
        }
        assert!(start.elapsed() < Duration::from_secs(120), "{steps}");
    }
    let total = start.elapsed();
    let (after, before) = started.expect("a download");
    println!(
        "{count}: longest answer {longest:?}, other file after {after:?} and {before} steps, total {total:?}"
    );
    assert!(before < count, "the other file waited for every new ID");
    case.synced()?;
    assert!(settled(&daemon)?);
    assert!(sent(&case.lab.cloud).is_empty());
    Ok(())
}

#[test]
fn a_new_id_ends_the_running_download_of_the_old_one() -> io::Result<()> {
    let mut id = 0;
    let case = Case::new(1, HOUR, |library, remote| {
        id = library.file(remote, "film.mkv", 8_000_000);
    })?;
    case.lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(100),
    });
    let daemon = case.pair()?;
    assert!(case.receiving()?);
    case.lab
        .cloud
        .library(|library| library.overwrite(id, 50_000))?;
    case.check(&daemon)?;
    let start = Instant::now();
    case.synced()?;
    assert!(start.elapsed() < Duration::from_secs(8));
    assert_eq!(daemon.call(Command::Snapshot)?.warning, None);
    Ok(())
}

#[test]
fn killed_daemons_continue_with_the_saved_bytes() -> io::Result<()> {
    const SIZE: u64 = 1_500_000;
    let case = Case::new(4, HOUR, |library, remote| {
        for index in 0..6 {
            library.file(remote, format!("{index}.mkv"), SIZE);
        }
    })?;
    case.lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(4),
    });
    let mut daemon = case.pair()?;
    let mut rounds = 0;
    while rounds < 8 && case.receiving()? {
        thread::sleep(Duration::from_millis(37 * rounds));
        daemon.kill()?;
        daemon = case.start()?;
        rounds += 1;
    }
    assert!(rounds > 2, "{rounds}");
    case.synced()?;
    Ok(())
}

/// The inode and the time of its last rename, which a move away and back changes.
fn place(path: &Path) -> Option<(u64, i64, i64)> {
    let found = fs::symlink_metadata(path).ok()?;
    Some((found.ino(), found.ctime(), found.ctime_nsec()))
}

/// Kill the daemon after a file has its name and before the journal records it. Freeze it on each
/// arrival until the journal shows that moment. Return the path and the bytes of the file.
fn killed_before_the_record(case: &Case, updates: bool) -> io::Result<(PathBuf, Vec<u8>)> {
    let daemon = case.pair()?;
    let journal = rusqlite::Connection::open(case.lab.profile().join("runtime.sqlite"));
    let journal = journal.map_err(io::Error::other)?;
    let films = case.lab.cloud.library(|library| library.tree(case.remote));
    let mut film = films[Path::new("film.mkv")];
    for round in 0..200 {
        case.synced()?;
        let name = if updates {
            "film.mkv".into()
        } else {
            format!("{round}.mkv")
        };
        let path = case.local.join(&name);
        let inode = || fs::symlink_metadata(&path).map(|found| found.ino()).ok();
        let before = inode();
        film = case.lab.cloud.library(|library| match updates {
            true => library.overwrite(film, 60_000 + round),
            false => Ok(library.file(case.remote, &name, 60_000)),
        })?;
        case.check(&daemon)?;
        let deadline = Instant::now() + Duration::from_secs(40);
        while inode().is_none_or(|now| Some(now) == before) {
            assert!(Instant::now() < deadline, "no new version");
            std::hint::spin_loop();
        }
        let process = daemon.id() as libc::pid_t;
        // SAFETY: This is our own child, and nobody has waited for it.
        unsafe { libc::kill(process, libc::SIGSTOP) };
        let count = "SELECT count(*) FROM operations WHERE ambiguous=1";
        let unrecorded = journal.query_row(count, [], |row| row.get::<_, u64>(0));
        if unrecorded.is_ok_and(|count| count == 1) {
            daemon.kill()?;
            return Ok((path, case.lab.cloud.library(|library| library.bytes(film))?));
        }
        // SAFETY: The same child.
        unsafe { libc::kill(process, libc::SIGCONT) };
    }
    panic!("the moment never came");
}

#[test]
fn a_file_in_its_place_never_leaves_it_after_a_kill() -> io::Result<()> {
    for updates in [false, true] {
        let case = Case::new(1, HOUR, |library, remote| {
            library.file(remote, "film.mkv", 50_000);
        })?;
        let (path, bytes) = killed_before_the_record(&case, updates)?;
        let arrived = place(&path);
        assert_eq!(fs::read(&path)?, bytes);
        sent(&case.lab.cloud);
        for pause in [0, 10, 40] {
            let daemon = case.start()?;
            thread::sleep(Duration::from_millis(pause));
            daemon.kill()?;
            assert_eq!(place(&path), arrived, "it left: {updates} {pause}");
        }
        let mut program = fs::File::options().append(true).open(&path)?;
        let daemon = case.start()?;
        case.check(&daemon)?;
        case.finished(&daemon)?;
        assert_eq!(place(&path), arrived, "it left: {updates}");
        assert_eq!(sent(&case.lab.cloud), [""; 0]);
        program.write_all(b" and an edit")?;
        case.check(&daemon)?;
        let edited = || Ok::<_, io::Error>(daemon.call(Command::Snapshot)?.warning);
        let deadline = Instant::now() + Duration::from_secs(40);
        while !edited()?.is_some_and(|text| text.contains("You changed or replaced")) {
            assert!(Instant::now() < deadline, "the edit is hidden");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fs::read(&path)?, [&bytes[..], b" and an edit"].concat());
    }
    Ok(())
}

#[test]
fn cut_damaged_and_refused_replies_do_not_reach_the_folder() -> io::Result<()> {
    let case = Case::new(4, HOUR, |library, remote| {
        for index in 0..12 {
            library.file(remote, format!("{index:02}.mkv"), 200_000);
        }
    })?;
    let daemon = case.start()?;
    case.lab.cloud.set_link(Link {
        delay: Duration::from_millis(5),
        pace: Duration::from_millis(1),
    });
    let listed = case.listed()?;
    daemon.pair("films", &case.local, case.remote)?;
    let faults = [
        Fault::CutReply,
        Fault::LostReply,
        Fault::Limited(1),
        Fault::Unavailable,
    ];
    for fault in faults {
        case.lab.cloud.fail(2, fault);
        thread::sleep(Duration::from_millis(60));
        for (path, bytes) in files(&case.local)? {
            assert_eq!(listed.get(&path), Some(&bytes), "{path:?}");
        }
    }
    case.synced()?;
    case.lab.cloud.take_unused();
    Ok(())
}

#[test]
fn stop_ends_the_running_download_and_start_resumes_it() -> io::Result<()> {
    let case = Case::new(1, HOUR, |library, remote| {
        library.file(remote, "film.mkv", 6_000_000);
    })?;
    case.lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(5),
    });
    let daemon = case.pair()?;
    assert!(case.receiving()?);
    thread::sleep(Duration::from_millis(100));
    daemon.call(Command::Stop)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while case.lab.cloud.open() > 0 {
        assert!(Instant::now() < deadline, "still downloading");
        thread::sleep(Duration::from_millis(5));
    }
    sent(&case.lab.cloud);
    assert_eq!(files(&case.local)?.len(), 0);
    daemon.call(Command::Start)?;
    case.synced()?;
    let requests = sent(&case.lab.cloud);
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].ends_with("bytes=0-"), "{requests:?}");
    Ok(())
}

/// The bytes in private storage of the only file that downloads.
fn staged(case: &Case) -> io::Result<u64> {
    let stage = stage(&case.lab.profile())?;
    Ok(stage.map_or(0, |path| fs::metadata(path).map_or(0, |meta| meta.len())))
}

fn stages(case: &Case, bytes: u64) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while staged(case)? < bytes {
        assert!(Instant::now() < deadline, "{bytes} bytes did not arrive");
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[test]
fn a_finished_download_waits_for_a_fresh_listing_and_comparison() -> io::Result<()> {
    finish_during_failed_check(false)
}

#[test]
fn a_failed_notification_check_keeps_the_completed_download_private() -> io::Result<()> {
    finish_during_failed_check(true)
}

fn finish_during_failed_check(events: bool) -> io::Result<()> {
    const SIZE: u64 = 200_000;
    for (changed, new_id) in [(false, false), (true, false), (true, true)] {
        let mut id = 0;
        let mut case = Case::new(1, HOUR, |library, remote| {
            id = library.file(remote, "film.mkv", SIZE);
        })?;
        case.lab.events = events;
        let cloud = &case.lab.cloud;
        let other = cloud.library(|library| library.folder(0, "Other"));
        cloud.hold();
        let daemon = case.two_pairs(other)?;
        stages(&case, 1)?;
        cloud.refuse_folder(case.remote, Some((403, "AccessDenied")));
        if events {
            case.wait("no notification connection", |_| Ok(cloud.listeners() == 1))?;
            cloud.tell(sync_lab::Frame::Text(format!(
                r#"{{"type":"file_update","value":{{"id":{id}}}}}"#
            )));
        } else {
            case.check(&daemon)?;
        }
        shows(&daemon, "HTTP 403")?;
        cloud.release();
        let progress = || -> io::Result<_> {
            let folders = daemon.call(Command::Snapshot)?.folders.unwrap();
            let pair = folders
                .pairs
                .iter()
                .find(|pair| pair.name == "films")
                .unwrap();
            Ok(pair.downloads.unwrap_or_default())
        };
        case.wait("the worker did not finish", |found| {
            assert!(found.is_empty(), "published during listing failure");
            Ok(progress()?.running == 0)
        })?;
        assert_eq!(progress()?.waiting, 1);
        assert_eq!(staged(&case)?, SIZE);
        assert_eq!(asked(&case, id), 1);
        cloud.library(|library| library.file(other, "track", 1000));
        daemon.call(Command::Retry {
            account: ACCOUNT,
            name: "other".into(),
        })?;
        let track = case.local.with_file_name("other").join("track");
        case.wait("the other pair stalled", |found| {
            assert!(found.is_empty());
            track.try_exists()
        })?;
        if changed {
            if new_id {
                id = cloud.library(|library| library.overwrite(id, SIZE + 1))?;
            } else {
                cloud.library(|library| library.rewrite(id, SIZE + 1))?;
            }
            cloud.hold();
        }
        cloud.refuse_folder(case.remote, None);
        case.check(&daemon)?;
        if changed {
            case.wait("replacement did not start", |found| {
                assert!(found.is_empty(), "published the previous version");
                Ok(progress()?.running == 1)
            })?;
            cloud.release();
        }
        case.synced()?;
        case.finished(&daemon)?;
        assert_eq!(asked(&case, id), usize::from(changed));
    }
    Ok(())
}

#[test]
fn a_file_that_finished_around_a_sign_out_arrives_after_the_next_sign_in() -> io::Result<()> {
    const SIZE: u64 = 200_000;
    for (refused, update) in [(false, false), (false, true), (true, false)] {
        let mut id = 0;
        let case = Case::new(1, HOUR, |library, remote| {
            id = library.file(remote, "film.mkv", if update { 1_000 } else { SIZE });
        })?;
        let daemon = case.lab.daemon()?;
        daemon.sign_in(&case.lab.cloud)?;
        case.lab.cloud.hold();
        daemon.pair("films", &case.local, case.remote)?;
        if update {
            case.synced()?;
            case.lab
                .cloud
                .library(|library| library.overwrite(id, SIZE))?;
            case.check(&daemon)?;
        }
        stages(&case, 1)?;
        let before = files(&case.local)?;
        // The last bytes arrive while a command waits for put.io.
        case.lab.cloud.set_link(Link {
            delay: Duration::from_secs(4),
            pace: Duration::ZERO,
        });
        if refused {
            case.lab.cloud.revoke();
        }
        case.lab.cloud.take_requests();
        thread::scope(|scope| -> io::Result<()> {
            let waiting = scope.spawn(|| daemon.call(Command::Folders));
            let deadline = Instant::now() + Duration::from_secs(3);
            while !case.lab.cloud.was_asked() {
                assert!(Instant::now() < deadline, "put.io was not asked");
                thread::sleep(Duration::from_millis(5));
            }
            case.lab.cloud.release();
            stages(&case, SIZE)?;
            thread::sleep(Duration::from_millis(500));
            if !refused {
                daemon.call(Command::Logout)?;
            }
            assert!(waiting.join().expect("a reply").is_err());
            Ok(())
        })?;
        case.lab.cloud.set_link(Link::default());
        assert_eq!(daemon.call(Command::Snapshot)?.account, None);
        thread::sleep(Duration::from_secs(1));
        assert!(files(&case.local)? == before, "published after a sign-out");
        assert_eq!(staged(&case)?, SIZE);
        sent(&case.lab.cloud);
        daemon.sign_in(&case.lab.cloud)?;
        case.synced()?;
        assert_eq!(sent(&case.lab.cloud), [""; 0]);
    }
    Ok(())
}

#[test]
fn a_sign_out_uses_no_attempts() -> io::Result<()> {
    let case = Case::new(1, HOUR, |library, remote| {
        library.file(remote, "film.mkv", 100_000);
    })?;
    // Progress would renew the attempts, so sign out before the first byte arrives.
    case.lab.cloud.set_link(Link {
        delay: Duration::from_millis(200),
        pace: Duration::ZERO,
    });
    // On a slow machine, the file must not end before the sign-out.
    case.lab.cloud.hold();
    let daemon = case.lab.daemon()?;
    daemon.sign_in(&case.lab.cloud)?;
    daemon.pair("films", &case.local, case.remote)?;
    for _ in 0..3 {
        assert!(case.receiving()?);
        daemon.call(Command::Logout)?;
        // The user can start one sign-in every two seconds.
        thread::sleep(Duration::from_millis(2_100));
        daemon.sign_in(&case.lab.cloud)?;
    }
    case.lab.cloud.release();
    case.synced()?;
    assert_eq!(daemon.call(Command::Snapshot)?.warning, None);
    Ok(())
}

#[test]
fn a_lost_network_uses_no_attempts() -> io::Result<()> {
    let case = Case::new(4, HOUR, |library, remote| {
        for index in 0..40 {
            library.file(remote, format!("{index:02}.mkv"), 100_000);
        }
    })?;
    case.lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(5),
    });
    let daemon = case.pair()?;
    assert!(case.receiving()?);
    case.lab.cloud.set_offline(true);
    thread::sleep(Duration::from_secs(9));
    let warning = daemon.call(Command::Snapshot)?.warning;
    assert!(warning.is_some_and(|text| text.contains("put.io")));
    case.lab.cloud.set_offline(false);
    case.synced()
}

#[test]
fn the_shipped_schedule_downloads_four_files_at_once_and_continues_after_a_restart()
-> io::Result<()> {
    let shipped = sync_daemon::Network::from(sync_daemon::client())
        .downloads
        .expect("The shipped program downloads.");
    assert_eq!(shipped.every, Duration::from_secs(15 * 60));
    let case = Case::new(shipped.at_once, shipped.every, |library, remote| {
        for index in 0..9 {
            library.file(remote, format!("{index}.mkv"), 400_000);
        }
    })?;
    // The stand-in keeps the held requests of a killed daemon open, so count new requests.
    let four_start = || {
        let (mut asked, deadline) = (0, Instant::now() + Duration::from_secs(20));
        while asked < 4 {
            assert!(Instant::now() < deadline, "{asked} files asked");
            thread::sleep(Duration::from_millis(5));
            asked += sent(&case.lab.cloud).len();
        }
        thread::sleep(Duration::from_secs(1));
        assert_eq!(asked + sent(&case.lab.cloud).len(), 4);
    };
    case.lab.cloud.hold();
    let daemon = case.pair()?;
    four_start();
    assert!(files(&case.local)?.is_empty());
    drop(daemon);
    let _daemon = case.start()?;
    four_start();
    case.lab.cloud.release();
    case.synced()
}

#[test]
fn a_stalled_file_does_not_hold_back_the_others() -> io::Result<()> {
    let case = Case::new(1, HOUR, |library, remote| {
        for index in 0..20 {
            library.file(remote, format!("{index:02}.mkv"), 50_000);
        }
    })?;
    let daemon = case.start()?;
    case.lab.cloud.hold_file("00.mkv");
    daemon.pair("films", &case.local, case.remote)?;
    case.wait("others wait", |found| Ok(found.len() >= 19))?;
    Ok(())
}

#[test]
fn a_missing_drive_waits_and_is_never_recreated() -> io::Result<()> {
    let case = Case::new(2, HOUR, |library, remote| {
        for index in 0..10 {
            library.file(remote, format!("{index}.mkv"), 400_000);
        }
    })?;
    case.lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(5),
    });
    let daemon = case.pair()?;
    assert!(case.receiving()?);
    let away = case.local.with_file_name("away");
    fs::rename(&case.local, &away)?;
    thread::sleep(Duration::from_secs(3));
    assert!(!case.local.try_exists()?);
    assert!(daemon.call(Command::Snapshot)?.warning.is_some());
    sent(&case.lab.cloud);
    fs::rename(&away, &case.local)?;
    case.synced()?;
    let repeated = sent(&case.lab.cloud);
    assert!(repeated.len() <= 10, "{repeated:?}");
    Ok(())
}

#[test]
fn a_new_put_io_folder_replaces_the_running_download() -> io::Result<()> {
    let case = Case::new(1, HOUR, |library, remote| {
        library.file(remote, "old.mkv", 8_000_000);
    })?;
    let other = case.lab.cloud.library(|library| {
        let other = library.folder(0, "Other");
        library.file(other, "new.mkv", 50_000);
        other
    });
    case.lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(20),
    });
    let daemon = case.pair()?;
    assert!(case.receiving()?);
    daemon.pair("films", &case.local, other)?;
    case.wait("old download runs", |found| Ok(found.len() == 1))?;
    assert!(files(&case.local)?.contains_key(Path::new("new.mkv")));
    Ok(())
}

#[test]
fn an_outage_of_the_media_hosts_uses_no_attempts() -> io::Result<()> {
    let case = Case::new(4, HOUR, |library, remote| {
        for index in 0..10 {
            library.file(remote, format!("{index}.mkv"), 100_000);
        }
    })?;
    case.lab.cloud.set_media_down(true);
    let daemon = case.pair()?;
    thread::sleep(Duration::from_secs(9));
    let warning = daemon.call(Command::Snapshot)?.warning;
    assert!(warning.is_some_and(|text| text.contains("does not answer")));
    case.lab.cloud.set_media_down(false);
    case.synced()
}

#[test]
fn slow_checks_leave_time_for_downloads() -> io::Result<()> {
    let case = Case::new(2, Duration::from_millis(100), |library, remote| {
        for index in 0..10 {
            library.file(remote, format!("{index}.mkv"), 1_000);
        }
    })?;
    let other = case.lab.cloud.library(|library| library.folder(0, "Other"));
    case.lab.cloud.set_link(Link {
        delay: Duration::from_millis(60),
        pace: Duration::ZERO,
    });
    let _daemon = case.two_pairs(other)?;
    case.synced()?;
    let cloud = &case.lab.cloud;
    cloud.library(|library| library.file(other, "late.mkv", 1_000));
    let late = case.local.with_file_name("other").join("late.mkv");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !late.try_exists()? {
        assert!(
            Instant::now() < deadline,
            "the second pair is never checked"
        );
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

#[test]
fn a_check_after_an_outage_keeps_every_folder_pair_available() -> io::Result<()> {
    let case = Case::new(2, EVERY, |library, remote| {
        library.file(remote, "a.mkv", 1_000);
    })?;
    let other = case.lab.cloud.library(|library| library.folder(0, "Other"));
    let daemon = case.two_pairs(other)?;
    case.synced()?;
    case.lab.cloud.set_offline(true);
    assert!(daemon.call(Command::Folders).is_err());
    case.lab.cloud.set_offline(false);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let folders = daemon.call(Command::Snapshot)?.folders;
        if let Some(folders) = folders {
            let text = format!("{folders:?}");
            assert!(!text.contains(" is gone"), "{text}");
            return Ok(());
        }
        assert!(Instant::now() < deadline, "no check");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn files_that_never_fit_cost_little_and_hold_back_nothing() -> io::Result<()> {
    let case = Case::new(2, EVERY, |library, remote| {
        for index in 0..300 {
            library.promise(remote, format!("{index:03}.mkv"), (1 << 50) - index);
        }
        library.file(remote, "small.mkv", 1_000);
    })?;
    let daemon = case.pair()?;
    case.wait("the small file waits", |found| Ok(found.len() == 1))?;
    case.lab.cloud.set_link(Link {
        delay: Duration::from_millis(300),
        ..Link::default()
    });
    for _ in 0..30 {
        let warning = daemon.call(Command::Snapshot)?.warning;
        let shown = warning.as_ref().is_some_and(|text| {
            text.contains("has no space for these files. Free up space on it.")
        });
        assert!(shown, "{warning:?}");
        thread::sleep(Duration::from_millis(50));
    }
    case.lab.cloud.set_link(Link::default());
    let before = processor_time(daemon.id())?;
    thread::sleep(Duration::from_secs(5));
    let used = processor_time(daemon.id())? - before;
    assert!(used < 2.0, "{used} s");
    Ok(())
}

#[test]
fn a_long_pause_from_put_io_is_shown_until_it_ends() -> io::Result<()> {
    let case = Case::new(1, HOUR, |library, remote| {
        library.file(remote, "a.mkv", 1_000);
    })?;
    case.lab.cloud.limit_media(Some(600));
    let daemon = case.pair()?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let warning = daemon.call(Command::Snapshot)?.warning;
        if warning.is_some_and(|text| text.contains("a pause of 10 min")) {
            return Ok(());
        }
        assert!(Instant::now() < deadline, "no warning");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_pause_of_a_year_becomes_one_hour_also_when_an_older_build_saved_it() -> io::Result<()> {
    const YEAR: u64 = 365 * 24 * 3600;
    let case = Case::new(1, HOUR, |library, remote| {
        library.file(remote, "a.mkv", 1_000);
    })?;
    let shown = |daemon: &Daemon| -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let warning = daemon.call(Command::Snapshot)?.warning;
            let warning = warning.unwrap_or_default();
            if let Some((_, pause)) = warning.split_once("a pause of ") {
                let minutes: u64 = pause.split(' ').next().unwrap().parse().unwrap();
                assert!((50..=60).contains(&minutes), "{warning}");
                return Ok(());
            }
            assert!(Instant::now() < deadline, "no warning");
            thread::sleep(Duration::from_millis(50));
        }
    };
    let saved = || {
        let db = rusqlite::Connection::open(case.lab.profile().join("runtime.sqlite")).unwrap();
        let query = "SELECT seconds FROM deadlines WHERE scope='media'";
        db.query_row(query, [], |row| row.get::<_, i64>(0)).unwrap()
    };
    case.lab.cloud.limit_media(Some(YEAR));
    let daemon = case.pair()?;
    shown(&daemon)?;
    daemon.kill()?;
    let db = rusqlite::Connection::open(case.lab.profile().join("runtime.sqlite")).unwrap();
    db.execute("UPDATE deadlines SET seconds=seconds+?1", [YEAR as i64])
        .unwrap();
    drop(db);
    let old = saved();
    let daemon = case.start()?;
    shown(&daemon)?;
    daemon.kill()?;
    let first = saved();
    assert!(first < old);
    thread::sleep(Duration::from_millis(1_100));
    let daemon = case.start()?;
    shown(&daemon)?;
    daemon.kill()?;
    assert_eq!(saved(), first);
    Ok(())
}

/// Seconds of processor time, as `ps` reports them.
fn processor_time(process: u32) -> io::Result<f64> {
    let id = process.to_string();
    let output = std::process::Command::new("ps")
        .args(["-o", "time=", "-p", &id])
        .output()?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.trim().split([':', '-']).try_fold(0.0, |total, part| {
        let part: f64 = part.parse().map_err(io::Error::other)?;
        Ok(total * 60.0 + part)
    })
}

#[test]
fn all_downloads_share_a_limit_that_can_change_at_any_time() -> io::Result<()> {
    let case = Case::new(4, HOUR, |library, remote| {
        for index in 0..4 {
            library.file(remote, format!("{index}.mkv"), 4_096_000);
        }
    })?;
    let daemon = case.start()?;
    let limit = |kib| {
        let revision = daemon.call(Command::Snapshot)?.revision;
        daemon.call(Command::SetLimit { revision, kib })
    };
    let received = || -> io::Result<u64> {
        let folders = daemon.call(Command::Snapshot)?.folders;
        let pairs = folders.into_iter().flat_map(|folders| folders.pairs);
        let downloads = pairs.filter_map(|pair| pair.downloads);
        Ok(downloads.map(|found| found.received).sum())
    };
    // The bytes of a moment, and how many the limit allows then. A busy machine only receives less.
    let measure = |kib: u32| -> io::Result<(u64, u64)> {
        let (start, before) = (Instant::now(), received()?);
        thread::sleep(Duration::from_millis(1500));
        let bytes = received()? - before;
        let seconds = start.elapsed().as_secs_f64();
        assert_eq!(files(&case.local)?.len(), 0);
        let burst = 0.1;
        let blocks = 5.0 * 8192.0;
        let allowed = f64::from(kib) * 1024.0 * (seconds + burst) + blocks;
        Ok((bytes, allowed as u64))
    };
    limit(1000)?;
    daemon.pair("films", &case.local, case.remote)?;
    assert!(case.receiving()?);
    let (bytes, allowed) = measure(1000)?;
    assert!(bytes <= allowed, "{bytes} of {allowed}");

    limit(250)?;
    // The daemon can finish other work before it uses the new limit.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (bytes, allowed) = measure(250)?;
        if (1..=allowed).contains(&bytes) {
            break;
        }
        assert!(Instant::now() < deadline, "{bytes} of {allowed}");
    }

    let left = 4 * 4_096_000 - received()?;
    let start = Instant::now();
    limit(1_048_576)?;
    case.synced()?;
    let slow = Duration::from_secs(left / (250 * 1024));
    let took = start.elapsed();
    assert!(took < slow, "{took:?}, and {slow:?} at the old limit");
    let requests = sent(&case.lab.cloud);
    assert!(
        requests.iter().all(|line| line.ends_with("bytes=0-")),
        "{requests:?}"
    );
    Ok(())
}

#[test]
fn a_folder_pair_can_have_its_own_lower_limit() -> io::Result<()> {
    let case = Case::new(2, HOUR, |library, remote| {
        library.file(remote, "slow.mkv", 3_000_000);
    })?;
    let other = case.lab.cloud.library(|library| {
        let other = library.folder(0, "Other");
        library.file(other, "fast.mkv", 300_000);
        other
    });
    let start = Instant::now();
    let _daemon = case.limited_pair(500, other)?;
    let fast = case.local.with_file_name("other").join("fast.mkv");
    while !fast.try_exists()? {
        assert_eq!(files(&case.local)?.len(), 0, "the limit does not hold");
        assert!(start.elapsed() < Duration::from_secs(30), "no download");
        thread::sleep(Duration::from_millis(5));
    }
    case.synced()?;
    assert!(start.elapsed() > Duration::from_secs(5));
    Ok(())
}

#[test]
fn a_file_that_fails_three_times_waits_for_retry() -> io::Result<()> {
    let case = Case::new(1, HOUR, |library, remote| {
        library.file(remote, "bad.mkv", 100_000);
        library.file(remote, "good.mkv", 100_000);
    })?;
    case.lab.cloud.damage_file(Some("bad.mkv"));
    let daemon = case.pair()?;
    let deadline = Instant::now() + Duration::from_secs(40);
    let held = |daemon: &Daemon| -> io::Result<bool> {
        let warning = daemon.call(Command::Snapshot)?.warning;
        Ok(warning.is_some_and(|text| {
            text.contains("bad.mkv did not arrive after three attempts")
                && text.contains("folders retry")
        }))
    };
    while !held(&daemon)? {
        assert!(Instant::now() < deadline, "never held");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(files(&case.local)?.len(), 1);
    case.lab.cloud.damage_file(None);
    drop(daemon);
    case.lab.cloud.take_requests();
    let daemon = case.start()?;
    thread::sleep(Duration::from_secs(3));
    assert!(held(&daemon)?);
    assert_eq!(sent(&case.lab.cloud), [""; 0]);
    let other = daemon.call(Command::Retry {
        account: ACCOUNT,
        name: "other".into(),
    });
    assert!(other.is_err());
    let reply = daemon.call(Command::Retry {
        account: ACCOUNT,
        name: "films".into(),
    })?;
    assert!(
        !reply
            .warning
            .is_some_and(|text| text.contains("folders retry"))
    );
    case.synced()?;
    assert_eq!(daemon.call(Command::Snapshot)?.warning, None);
    Ok(())
}

/// One file that put.io lists but refuses, beside others. Checks follow each other quickly.
fn refused(status: u16, others: usize) -> io::Result<(Case, u64)> {
    let mut bad = 0;
    let case = Case::new(2, EVERY, |library, remote| {
        bad = library.file(remote, "bad.mkv", 100_000);
        for index in 0..others {
            library.file(remote, format!("{index:02}.mkv"), 100_000);
        }
    })?;
    case.lab.cloud.refuse_file(bad, Some(status));
    Ok((case, bad))
}

fn shows(daemon: &Daemon, text: &str) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let warning = daemon.call(Command::Snapshot)?.warning.unwrap_or_default();
        if warning.contains(text) {
            return Ok(());
        }
        assert!(Instant::now() < deadline, "status says {warning:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// A running check also shows a warning for a moment.
fn no_warning(daemon: &Daemon) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while daemon.call(Command::Snapshot)?.warning.is_some() {
        assert!(Instant::now() < deadline, "status still names the file");
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

const REFUSED: &str = "films: Cannot download bad.mkv: put.io no longer has this file.";
const WAITS: &str = "films: bad.mkv did not arrive after three attempts. put.io no longer has this file. Run \"putio-sync folders retry films\".";
const MINUTE: Duration = Duration::from_secs(60);
/// Several checks.
const CHECKS: Duration = Duration::from_secs(2);

fn asked(case: &Case, id: u64) -> usize {
    let route = format!("GET /v2/files/{id}/download");
    let requests = case.lab.cloud.take_requests();
    let asked = requests.iter().filter(|line| line.starts_with(&route));
    asked.count()
}

/// The next attempt starts only after `least`, and before 1.5 times of it.
fn waits_for(case: &Case, id: u64, least: Duration) -> io::Result<()> {
    case.lab.pass(least - Duration::from_secs(30))?;
    thread::sleep(CHECKS);
    assert_eq!(asked(case, id), 0);
    case.lab.pass(least / 2 + Duration::from_secs(30))?;
    thread::sleep(CHECKS);
    assert_eq!(asked(case, id), 1);
    Ok(())
}

#[test]
fn a_refused_file_waits_after_three_attempts_across_checks_and_restarts() -> io::Result<()> {
    let (case, bad) = refused(404, 6)?;
    let mut daemon = case.pair()?;
    shows(&daemon, REFUSED)?;
    case.wait("the other files wait", |found| Ok(found.len() == 6))?;
    for (wait, next) in [(MINUTE, REFUSED), (MINUTE * 15, WAITS)] {
        thread::sleep(CHECKS);
        for _ in 0..3 {
            shows(&daemon, REFUSED)?;
            daemon.kill()?;
            daemon = case.start()?;
        }
        shows(&daemon, REFUSED)?;
        assert!(asked(&case, bad) <= 1);
        waits_for(&case, bad, wait)?;
        shows(&daemon, next)?;
    }
    daemon.kill()?;
    let daemon = case.start()?;
    shows(&daemon, WAITS)?;
    let plan = daemon.plan("films")?;
    let items: Vec<_> = plan.iter().map(|item| (item.remote, item.action)).collect();
    assert_eq!(items, [(Some(bad), Action::Download)]);
    case.lab.pass(MINUTE * 60 * 24)?;
    case.lab.cloud.refuse_file(bad, None);
    thread::sleep(CHECKS);
    assert_eq!(asked(&case, bad), 0);
    case.check(&daemon)?;
    case.synced()?;
    assert_eq!(asked(&case, bad), 1);
    no_warning(&daemon)
}

#[test]
fn retry_after_the_third_refusal_gives_three_new_attempts() -> io::Result<()> {
    let (case, bad) = refused(404, 0)?;
    let daemon = case.pair()?;
    shows(&daemon, REFUSED)?;
    assert_eq!(asked(&case, bad), 1);
    for round in 0..2 {
        for (wait, next) in [(MINUTE, REFUSED), (MINUTE * 15, WAITS)] {
            waits_for(&case, bad, wait)?;
            shows(&daemon, next)?;
        }
        if round == 0 {
            case.check(&daemon)?;
            shows(&daemon, REFUSED)?;
            thread::sleep(CHECKS);
            assert_eq!(asked(&case, bad), 1);
        }
    }
    Ok(())
}

#[test]
fn a_refused_file_is_named_again_after_another_file_recovered() -> io::Result<()> {
    let (case, bad) = refused(404, 1)?;
    let daemon = case.pair()?;
    shows(&daemon, REFUSED)?;
    case.synced_except("bad.mkv")?;
    let other = case
        .lab
        .cloud
        .library(|library| library.file(case.remote, "late.mkv", 100_000));
    case.lab.cloud.damage_file(Some("late.mkv"));
    let deadline = Instant::now() + Duration::from_secs(20);
    while asked(&case, other) == 0 {
        assert!(Instant::now() < deadline, "late.mkv was never requested");
        thread::sleep(Duration::from_millis(20));
    }
    case.lab.cloud.damage_file(None);
    case.synced_except("bad.mkv")?;
    let warning = daemon.call(Command::Snapshot)?.warning;
    assert_eq!(warning.as_deref(), Some(REFUSED));
    assert_eq!(asked(&case, bad), 0);
    Ok(())
}

#[test]
fn a_file_is_not_named_while_it_downloads_again_or_after_that() -> io::Result<()> {
    let mut bad = 0;
    let case = Case::new(1, HOUR, |library, remote| {
        bad = library.file(remote, "bad.mkv", 100_000);
    })?;
    case.lab.cloud.refuse_file(bad, Some(503));
    let daemon = case.pair()?;
    shows(&daemon, "Cannot download bad.mkv")?;
    case.lab.cloud.hold();
    case.lab.cloud.refuse_file(bad, None);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = daemon.call(Command::Snapshot)?;
        let pairs = status.folders.into_iter().flat_map(|folders| folders.pairs);
        let mut downloads = pairs.filter_map(|pair| pair.downloads);
        if downloads.any(|found| found.running == 1 && found.received > 0) {
            assert_eq!(status.warning, None);
            break;
        }
        assert!(Instant::now() < deadline, "no second attempt");
        thread::sleep(Duration::from_millis(20));
    }
    case.lab.cloud.release();
    case.synced()?;
    no_warning(&daemon)
}

#[test]
fn a_refused_file_is_named_without_a_gap_during_checks() -> io::Result<()> {
    let (case, _) = refused(404, 1)?;
    let daemon = case.pair()?;
    shows(&daemon, REFUSED)?;
    case.synced_except("bad.mkv")?;
    let end = Instant::now() + CHECKS;
    while Instant::now() < end {
        let warning = daemon.call(Command::Snapshot)?.warning;
        assert_eq!(warning.as_deref(), Some(REFUSED));
    }
    Ok(())
}

#[test]
fn a_refused_file_is_named_after_a_restart_while_slow_files_download() -> io::Result<()> {
    let (case, bad) = refused(404, 0)?;
    let daemon = case.pair()?;
    shows(&daemon, REFUSED)?;
    daemon.kill()?;
    case.lab.cloud.library(|library| {
        for index in 0..4 {
            library.file(case.remote, format!("{index:02}.mkv"), 100_000);
        }
    });
    case.lab.cloud.hold();
    asked(&case, bad);
    let daemon = case.start()?;
    shows(&daemon, REFUSED)?;
    assert_eq!(files(&case.local)?.len(), 0);
    case.lab.cloud.release();
    case.synced_except("bad.mkv")?;
    assert_eq!(asked(&case, bad), 0);
    Ok(())
}

#[test]
fn a_refused_file_that_put_io_no_longer_lists_needs_no_retry() -> io::Result<()> {
    let (case, bad) = refused(404, 1)?;
    let daemon = case.pair()?;
    shows(&daemon, REFUSED)?;
    case.lab.cloud.library(|library| library.remove(bad))?;
    no_warning(&daemon)?;
    case.synced()
}

#[test]
fn a_file_with_a_failing_server_is_named_and_uses_no_attempts() -> io::Result<()> {
    const TEXT: &str = "films: Cannot download bad.mkv: put.io has a problem (HTTP 503).";
    let (case, bad) = refused(503, 4)?;
    let daemon = case.pair()?;
    shows(&daemon, TEXT)?;
    case.wait("the other files wait", |found| Ok(found.len() == 4))?;
    thread::sleep(Duration::from_secs(8));
    shows(&daemon, TEXT)?;
    case.lab.cloud.refuse_file(bad, Some(404));
    shows(&daemon, REFUSED)?;
    case.lab.cloud.refuse_file(bad, Some(503));
    case.lab.pass(MINUTE * 2)?;
    shows(&daemon, TEXT)?;
    case.lab.cloud.refuse_file(bad, None);
    case.synced()
}

#[test]
fn a_file_without_a_checksum_waits_and_says_why() -> io::Result<()> {
    let mut new = 0;
    let case = Case::new(2, EVERY, |library, remote| {
        new = library.file(remote, "new.mkv", 1_000);
        library.file(remote, "old.mkv", 1_000);
    })?;
    let hide = |hidden| {
        case.lab
            .cloud
            .library(|library| library.hide_checksum(new, hidden))
    };
    hide(true)?;
    let daemon = case.pair()?;
    case.wait("the other file waits", |found| Ok(found.len() == 1))?;
    let plan = daemon.plan("films")?;
    let items: Vec<_> = plan.iter().map(|item| (item.remote, item.action)).collect();
    assert_eq!(items, [(Some(new), Action::Unlisted)]);
    thread::sleep(Duration::from_secs(1));
    assert_eq!(files(&case.local)?.len(), 1);
    hide(false)?;
    case.synced()
}

#[test]
fn a_file_waits_while_its_folder_cannot_keep_its_name() -> io::Result<()> {
    let (mut second, mut hidden) = (0, 0);
    let case = Case::new(2, EVERY, |library, remote| {
        let first = library.folder(remote, "Show");
        library.file(first, "one.mkv", 1_000);
        second = library.folder(remote, "show");
        hidden = library.file(second, "two.mkv", 1_000);
    })?;
    let daemon = case.pair()?;
    case.wait("the other file waits", |found| Ok(found.len() == 1))?;
    let plan = daemon.plan("films")?;
    let waits = |id| {
        plan.iter()
            .any(|item| item.remote == Some(id) && item.action == Action::FolderName)
    };
    assert!(waits(hidden), "{plan:?}");
    case.lab
        .cloud
        .library(|library| library.rename(second, "Other"))?;
    case.synced()
}

#[test]
#[ignore = "needs SYNC_LAB_SMALL_DRIVE, an empty drive of 4 MiB"]
fn interrupted_files_that_fit_together_all_finish() -> io::Result<()> {
    let mut case = Case::new(3, HOUR, |library, remote| {
        for index in 0..3 {
            library.file(remote, format!("{index}.mkv"), 1_000_000);
        }
    })?;
    let drive = small_drive()?;
    case.local = drive.join("films");
    fs::create_dir(&case.local)?;
    case.lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(100),
    });
    let daemon = case.pair()?;
    let used = || -> io::Result<u64> {
        let (mut total, mut pending) = (0, vec![drive.clone()]);
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let meta = entry.metadata()?;
                if meta.is_dir() {
                    pending.push(entry.path());
                }
                total += if meta.is_file() { meta.len() } else { 0 };
            }
        }
        Ok(total)
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while used()? < 2_000_000 {
        assert!(Instant::now() < deadline, "too slow");
        thread::sleep(Duration::from_millis(5));
    }
    daemon.call(Command::Stop)?;
    let filler = drive.join("filler");
    fs::write(&filler, vec![1; 700_000])?;
    case.lab.cloud.set_link(Link::default());
    daemon.call(Command::Start)?;
    case.synced()?;
    fs::remove_file(filler)?;
    drop(daemon);
    fs::remove_dir_all(&case.local)
}

fn small_drive() -> io::Result<PathBuf> {
    let drive = std::env::var_os("SYNC_LAB_SMALL_DRIVE").ok_or(io::ErrorKind::NotFound)?;
    Ok(drive.into())
}

#[test]
#[ignore = "needs SYNC_LAB_SMALL_DRIVE, an empty drive of 4 MiB"]
fn two_refused_files_never_block_each_other() -> io::Result<()> {
    let mut ids = Vec::new();
    let mut case = Case::new(2, HOUR, |library, remote| {
        ids.extend(["a.mkv", "b.mkv"].map(|name| library.file(remote, name, 2_400_000)));
    })?;
    case.local = small_drive()?.join("films");
    fs::create_dir(&case.local)?;
    for id in &ids {
        case.lab.cloud.refuse_file(*id, Some(404));
    }
    let daemon = case.pair()?;
    let mut asked = BTreeSet::<u64>::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        for line in case.lab.cloud.take_requests() {
            let of = |id: &&u64| line.starts_with(&format!("GET /v2/files/{id}/download"));
            asked.extend(ids.iter().find(of));
        }
        let folders = daemon.call(Command::Snapshot)?.folders;
        let pairs = folders.into_iter().flat_map(|folders| folders.pairs);
        let found = pairs.filter_map(|pair| pair.downloads).next();
        let found = found.unwrap_or_default();
        if asked.len() == 2 && (found.running, found.waiting) == (0, 2) {
            break;
        }
        assert!(Instant::now() < deadline, "{asked:?} {found:?}");
        thread::sleep(Duration::from_millis(20));
    }
    for id in &ids {
        case.lab.cloud.refuse_file(*id, None);
    }
    case.check(&daemon)?;
    case.wait("one file arrives", |found| Ok(found.len() == 1))?;
    shows(
        &daemon,
        "has no space for these files. Free up space on it.",
    )?;
    let first = files(&case.local)?.into_keys().next().expect("a file");
    fs::rename(case.local.join(&first), case.local.with_file_name("moved"))?;
    fs::remove_file(case.local.with_file_name("moved"))?;
    let other = case.listed()?.into_keys().find(|path| *path != first);
    let other = other.expect("another file");
    case.wait("the other file arrives", |found| {
        Ok(found.contains_key(&other))
    })?;
    drop(daemon);
    fs::remove_dir_all(&case.local)
}

#[test]
#[ignore = "needs SYNC_LAB_SMALL_DRIVE, an empty drive of 4 MiB"]
fn a_full_drive_waits_for_space() -> io::Result<()> {
    let mut case = Case::new(4, HOUR, |library, remote| {
        for index in 0..6 {
            library.file(remote, format!("{index}.mkv"), 500_000);
        }
    })?;
    case.local = small_drive()?.join("films");
    fs::create_dir(&case.local)?;
    let filler = case.local.with_file_name("filler");
    fs::write(&filler, vec![1; 2_500_000])?;
    let listed = case.listed()?;
    let daemon = case.pair()?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let warning = daemon.call(Command::Snapshot)?.warning;
        if warning
            .is_some_and(|text| text.contains("has no space for these files. Free up space on it."))
        {
            break;
        }
        assert!(Instant::now() < deadline, "no warning");
        thread::sleep(Duration::from_millis(50));
    }
    thread::sleep(Duration::from_secs(2));
    let found = files(&case.local)?;
    assert!(found.len() < listed.len());
    assert!(
        found
            .iter()
            .all(|(path, bytes)| listed.get(path) == Some(bytes))
    );
    fs::remove_file(filler)?;
    case.synced()?;
    drop(daemon);
    fs::remove_dir_all(&case.local)
}

#[test]
fn a_download_after_a_local_save_by_rename() -> io::Result<()> {
    let mut changed = 0;
    let case = Case::new(1, HOUR, |library, remote| {
        library.file(remote, "saved.mkv", 70_000);
        changed = library.file(remote, "changed.mkv", 70_000);
    })?;
    let daemon = case.pair()?;
    case.synced()?;
    case.lab
        .cloud
        .library(|library| library.overwrite(changed, 80_000))?;
    let (saved, copy) = (case.local.join("saved.mkv"), case.local.join("../copy"));
    fs::copy(&saved, &copy)?;
    fs::rename(&copy, &saved)?;
    case.check(&daemon)?;
    case.synced()
}

/// What can end or hold a running download without a request by the user to cancel it.
#[derive(Clone, Copy, Debug)]
enum End {
    Kill,
    LostStage,
    Stop,
    Pause,
    SignOut,
    Revoked,
    DriveAway,
    NewVersion,
    LeftAndReturned,
    Unpaired,
    TwoWay,
}

/// Apply settings with this mode for the folder pair, or without the folder pair.
fn configure(case: &Case, daemon: &Daemon, mode: Option<&str>) -> io::Result<()> {
    let (local, remote) = (&case.local, case.remote);
    let films = mode.map(|mode| {
        format!("[folders.{ACCOUNT}.pairs.films]\nlocal = {local:?}\nremote = {remote}\nmode = '{mode}'\n")
    });
    let config = format!(
        "download_limit_kib = 1048576\n{}",
        films.unwrap_or_default()
    );
    let preview = daemon.call(Command::Preview {
        account: ACCOUNT,
        revision: daemon.call(Command::Snapshot)?.revision,
        config,
    })?;
    let preview = preview.folders.and_then(|folders| folders.preview);
    let token = preview.ok_or(io::ErrorKind::NotFound)?.token;
    daemon.call(Command::Apply { token }).map(drop)
}

/// Wait until no transfer is left, and hold the next one. A held transfer cannot end.
fn quiet(case: &Case) {
    case.lab.cloud.release();
    let deadline = Instant::now() + Duration::from_secs(20);
    while case.lab.cloud.open() > 0 {
        assert!(Instant::now() < deadline, "still downloading");
        thread::sleep(Duration::from_millis(5));
    }
    case.lab.cloud.hold();
}

#[test]
fn a_download_that_the_user_did_not_cancel_is_never_listed_as_deleted() -> io::Result<()> {
    use End::*;
    for end in [
        Kill,
        LostStage,
        Stop,
        Pause,
        SignOut,
        Revoked,
        DriveAway,
        NewVersion,
        LeftAndReturned,
        Unpaired,
        TwoWay,
    ] {
        let mut show = 0;
        let case = Case::new(1, HOUR, |library, remote| {
            show = library.folder(remote, "Show");
            library.file(show, "first.mkv", 1_000);
        })?;
        let mut daemon = case.pair()?;
        case.synced()?;
        let cloud = &case.lab.cloud;
        let mut film = cloud.library(|library| library.file(show, "film.mkv", 3_000_000));
        cloud.set_link(Link {
            delay: Duration::ZERO,
            pace: Duration::from_millis(5),
        });
        case.check(&daemon)?;
        assert!(case.receiving()?, "{end:?}");
        cloud.hold();
        let restart = |daemon: Daemon| daemon.kill().and_then(|()| case.start());
        let pause = |daemon: &Daemon, paused| {
            let revision = daemon.call(Command::Snapshot)?.revision;
            let (account, name) = (ACCOUNT, "films".into());
            let pause = Command::Pause {
                account,
                revision,
                name,
                paused,
            };
            daemon.call(pause).map(drop)
        };
        match end {
            Kill => daemon = restart(daemon)?,
            LostStage => {
                daemon.kill()?;
                let root = case.local.parent().ok_or(io::ErrorKind::NotFound)?;
                let found = stage(root)?.or(stage(&case.lab.profile())?);
                fs::remove_file(found.expect("a staged file"))?;
                daemon = case.start()?;
            }
            Stop => {
                daemon.call(Command::Stop)?;
                quiet(&case);
                daemon.call(Command::Start)?;
            }
            Pause => {
                pause(&daemon, true)?;
                quiet(&case);
                pause(&daemon, false)?;
            }
            SignOut => {
                daemon.call(Command::Logout)?;
                quiet(&case);
                daemon = restart(daemon)?;
            }
            Revoked => {
                cloud.revoke();
                let _ = case.check(&daemon);
                shows(&daemon, "Credential refused.")?;
                daemon = restart(daemon)?;
            }
            DriveAway => {
                let away = case.local.with_file_name("away");
                fs::rename(&case.local, &away)?;
                let _ = case.check(&daemon);
                thread::sleep(Duration::from_secs(1));
                fs::rename(&away, &case.local)?;
            }
            NewVersion => {
                film = cloud.library(|library| library.overwrite(film, 2_000_000))?;
            }
            LeftAndReturned => {
                cloud.library(|library| library.move_to(film, 0))?;
                case.check(&daemon)?;
                quiet(&case);
                assert_eq!(daemon.plan("films")?, [], "{end:?}");
                cloud.library(|library| library.move_to(film, show))?;
            }
            Unpaired | TwoWay => {
                configure(&case, &daemon, matches!(end, TwoWay).then_some("two-way"))?;
                quiet(&case);
                configure(&case, &daemon, Some("download"))?;
            }
        }
        let mut last = Vec::new();
        for _ in 0..3 {
            let _ = case.check(&daemon);
            thread::sleep(Duration::from_millis(300));
            last = daemon.settled_plan("films")?;
            let items: Vec<_> = last.iter().map(|item| (item.remote, item.action)).collect();
            assert_eq!(items, [(Some(film), Action::Download)], "{end:?}");
        }
        cloud.release();
        cloud.set_link(Link::default());
        let _ = case.check(&daemon);
        case.synced()
            .map_err(|error| io::Error::other(format!("{end:?}: {error}, {last:?}")))?;
        assert_eq!(daemon.settled_plan("films")?, [], "{end:?}");
    }
    Ok(())
}

/// Nested folders with this name, from the top.
fn nest(library: &mut Library, top: u64, name: &str, levels: usize) -> Vec<u64> {
    let mut parent = top;
    let folders = (0..levels).map(|_| {
        parent = library.folder(parent, name);
        parent
    });
    folders.collect()
}

#[test]
fn odd_names_download_and_unusable_places_hold_back_only_themselves() -> io::Result<()> {
    let (mut deep, mut long, mut odd) = (Vec::new(), Vec::new(), [0; 2]);
    let case = Case::new(4, EVERY, |library, remote| {
        for name in ["plain", "a/b", "../up", "/etc", "line\nbreak", "\u{1b}[2J"] {
            library.file(remote, name, 1_000);
        }
        for (folder, file) in [("Dot", "."), ("Dots", ".."), ("Empty", "")] {
            let folder = library.folder(remote, folder);
            library.file(folder, file, 1_000);
        }
        odd = ["..", "x/\ty"].map(|name| library.folder(remote, name));
        for folder in odd {
            library.file(folder, "in", 1_000);
        }
        deep = nest(library, remote, "d", 70);
        long = nest(library, remote, &"n".repeat(250), 20);
        for (folder, name) in [(deep[9], "in"), (deep[69], "far"), (long[19], "far")] {
            library.file(folder, name, 1_000);
        }
    })?;
    let around = || -> io::Result<BTreeSet<_>> {
        let parent = case.local.parent().ok_or(io::ErrorKind::NotFound)?;
        let entries = fs::read_dir(parent)?.map(|entry| Ok(entry?.file_name()));
        entries.collect()
    };
    let before = around()?;
    let daemon = case.pair()?;
    let up = format!("_-{}/in", odd[0]);
    let tab = format!("x__y-{}/in", odd[1]);
    let tenth = format!("{}in", "d/".repeat(10));
    let expected: BTreeSet<PathBuf> = [
        "plain",
        "a_b",
        ".._up",
        "_etc",
        "line_break",
        "_[2J",
        "Dot/_",
        "Dots/_",
        "Empty/_",
        &up,
        &tab,
        &tenth,
    ]
    .map(PathBuf::from)
    .into();
    case.wait("a file is held back", |found| {
        Ok(found.keys().cloned().collect::<BTreeSet<_>>() == expected)
    })?;
    let plan = daemon.plan("films")?;
    assert!(
        plan.iter().all(|item| item.action == Action::Blocked),
        "{plan:?}"
    );
    let blocked: Vec<_> = plan.iter().filter_map(|item| item.remote).collect();
    assert_eq!(blocked.len(), 2, "{plan:?}");
    assert!(blocked.contains(&deep[63]), "{plan:?}");
    assert!(blocked.iter().any(|id| long.contains(id)), "{plan:?}");
    let mut after = around()?;
    after.remove(std::ffi::OsStr::new("meter"));
    assert_eq!(after, before);

    sent(&case.lab.cloud);
    drop(daemon);
    let daemon = case.start()?;
    assert_eq!(daemon.plan("films")?.len(), 2);
    thread::sleep(3 * EVERY);
    assert_eq!(sent(&case.lab.cloud), [""; 0]);
    Ok(())
}

#[test]
fn a_synced_file_follows_odd_names_and_stays_without_a_usable_place() -> io::Result<()> {
    let (mut ids, mut show) = (Vec::new(), 0);
    let case = Case::new(4, HOUR, |library, remote| {
        ids = (0..6)
            .map(|index| library.file(remote, format!("{index}.mkv"), 1_000 + index))
            .collect();
        show = library.folder(remote, "Show");
        library.file(show, "one.mkv", 2_000);
    })?;
    let daemon = case.pair()?;
    case.synced()?;
    let original = files(&case.local)?;
    sent(&case.lab.cloud);
    let new = case.lab.cloud.library(|library| {
        for (id, name) in ids.iter().zip(["a/b", "..", "", "line\nbreak"]) {
            library.rename(*id, name)?;
        }
        library.rename(show, "../Show")?;
        let far = nest(library, case.remote, "d", 70)[69];
        let long = nest(library, case.remote, &"n".repeat(250), 20)[19];
        library.move_to(ids[4], far)?;
        library.move_to(ids[5], long)?;
        io::Result::Ok(library.file(case.remote, "4.mkv", 3_000))
    })?;
    case.check(&daemon)?;
    case.wait("the new file waits", |found| {
        Ok(found.len() == original.len() + 1)
    })?;
    let contents = |found: &Files| found.values().cloned().collect::<BTreeSet<_>>();
    let kept = |daemon: &Daemon| -> io::Result<()> {
        let plan = daemon.settled_plan("films")?;
        let lost = |action| matches!(action, Action::Deleted | Action::DeletedInside);
        assert!(!plan.iter().any(|item| lost(item.action)), "{plan:?}");
        assert!(
            plan.iter().any(|item| item.action == Action::Blocked),
            "{plan:?}"
        );
        let found = files(&case.local)?;
        assert_eq!(found.len(), original.len() + 1);
        assert!(contents(&found).is_superset(&contents(&original)));
        Ok(())
    };
    // The new name is visible before the daemon receives and verifies the rename.
    // Wait for the pair to settle before asking for a plan or killing the daemon.
    let recorded = |daemon: &Daemon| -> io::Result<bool> {
        let folders = daemon.call(Command::Snapshot)?.folders;
        Ok(folders.into_iter().flat_map(|f| f.pairs).any(|pair| {
            pair.name == "films"
                && matches!(
                    pair.state,
                    Some(State::UpToDate | State::UpToDateWithProblems)
                )
        }))
    };
    // Each file follows to a place that this computer can use. The others stay.
    let folder = format!(".._Show-{show}/one.mkv");
    let moved = ["a_b", "_", "line_break", "4.mkv", "5.mkv", &folder].map(PathBuf::from);
    case.wait("the files move", |found| {
        Ok(moved.iter().all(|path| found.contains_key(path)) && recorded(&daemon)?)
    })?;
    kept(&daemon)?;
    drop(daemon);
    let daemon = case.start()?;
    case.check(&daemon)?;
    kept(&daemon)?;
    assert_eq!(sent(&case.lab.cloud).len(), 1);

    case.lab.cloud.library(|library| {
        for (index, id) in ids.iter().enumerate() {
            library.move_to(*id, case.remote)?;
            library.rename(*id, format!("{index}.mkv"))?;
        }
        library.remove(new)?;
        library.rename(show, "Show")
    })?;
    let copy = format!("4-{new}.mkv");
    fs::remove_file(case.local.join(&copy))
        .map_err(|error| io::Error::new(error.kind(), format!("cannot remove {copy}: {error}")))?;
    case.check(&daemon)?;
    let listed = case.listed()?;
    case.wait("the files move back", |found| {
        Ok(*found == listed && recorded(&daemon)?)
    })?;
    let plan = daemon.settled_plan("films")?;
    assert!(
        plan.iter().all(|item| item.action == Action::Blocked),
        "{plan:?}"
    );
    assert_eq!(sent(&case.lab.cloud), [""; 0]);
    Ok(())
}

#[test]
fn an_odd_name_never_stops_the_item_that_has_the_name() -> io::Result<()> {
    for late in [false, true] {
        let mut normal = [0; 3];
        let mut odd = [0; 3];
        let add_odd = |library: &mut Library, remote: u64| {
            let first = library.folder(remote, "a/b");
            library.file(first, "odd", 1_000);
            let second = library.file(remote, "c/d", 1_100);
            let third = library.folder(remote, "e/f");
            library.file(third, "odd", 1_200);
            [first, second, third]
        };
        let case = Case::new(4, HOUR, |library, remote| {
            if !late {
                odd = add_odd(library, remote);
            }
            normal[0] = library.folder(remote, "a_b");
            normal[1] = library.folder(remote, "c_d");
            normal[2] = library.file(remote, "e_f", 1_300);
            for folder in &normal[..2] {
                library.file(*folder, "one", 1_400);
            }
        })?;
        let daemon = case.pair()?;
        if late {
            case.synced()?;
            odd = case
                .lab
                .cloud
                .library(|library| add_odd(library, case.remote));
        } else {
            case.wait("a file waits", |found| Ok(found.len() == 6))?;
        }
        case.lab.cloud.library(|library| {
            for folder in &normal[..2] {
                library.file(*folder, "two", 1_500);
            }
        });
        case.check(&daemon)?;
        let expected: BTreeSet<_> = [
            "a_b/one".into(),
            "a_b/two".into(),
            "c_d/one".into(),
            "c_d/two".into(),
            "e_f".into(),
            format!("a_b-{}/odd", odd[0]),
            format!("c_d-{}", odd[1]),
            format!("e_f-{}/odd", odd[2]),
        ]
        .map(PathBuf::from)
        .into();
        case.wait("a new file waits", |found| {
            Ok(found.keys().cloned().collect::<BTreeSet<_>>() == expected)
        })?;
        assert_eq!(daemon.plan("films")?, []);
    }
    Ok(())
}
