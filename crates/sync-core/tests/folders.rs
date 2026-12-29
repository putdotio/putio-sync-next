#![cfg(any(target_os = "macos", target_os = "linux"))]

use rusqlite::Connection;
use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};
use sync_core::folders::{Catalog, Entry, FileId, Mode, PlanItem, listed_name};
use sync_core::planner::{Action, Version};
use sync_core::profile::{Profile, SavePhase};
use tempfile::TempDir;

const BASE: &str = "# Preserve this line\ndownload_limit_kib = 100\n";
const MARKER: &str = ".putio-sync-root";

fn entry(id: u64, parent: u64, name: &str, directory: bool) -> Entry {
    Entry {
        id: FileId::new(id),
        parent: FileId::new(parent),
        name: name.into(),
        directory,
        version: None,
    }
}

fn catalog(account: u64) -> io::Result<Catalog> {
    Catalog::new(
        account,
        [
            entry(1, 0, "Films", true),
            entry(2, 0, "Music", true),
            entry(3, 1, "Extras", true),
            entry(4, 3, "cache", true),
            entry(5, 4, "preview.jpg", false),
            entry(6, 2, "Static Bloom.flac", false),
            entry(7, 4, "preview.tmp", false),
        ],
    )
}

struct Disk {
    _dir: TempDir,
    root: PathBuf,
    films: PathBuf,
    music: PathBuf,
}

impl Disk {
    fn new() -> io::Result<Self> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().canonicalize()?;
        let root = base.join("profile");
        let films = base.join("Films");
        let music = base.join("Music");
        fs::create_dir(&root)?;
        fs::create_dir_all(films.join("Extras/cache"))?;
        fs::create_dir(&music)?;
        fs::write(films.join("Extras/cache/preview.jpg"), b"original")?;
        fs::write(films.join("Extras/cache/preview.tmp"), b"partial")?;
        fs::write(music.join(".DS_Store"), b"metadata")?;
        fs::write(music.join("Static Bloom.flac"), b"music")?;
        fs::write(root.join("config.toml"), BASE)?;
        Ok(Self {
            _dir: dir,
            root,
            films,
            music,
        })
    }

    fn config(&self) -> String {
        format!(
            "{BASE}[folders.7]\nexclude = ['*.tmp']\n\
            [folders.7.pairs.films]\nlocal = {:?}\nremote = 1\nmode = 'download'\n\
            exclude = ['**/cache/**']\n\
            [folders.7.pairs.music]\nlocal = {:?}\nremote = 2\nmode = 'two-way'\n\
            download_limit_kib = 42\n",
            self.films, self.music
        )
    }

    fn open(&self) -> io::Result<Profile> {
        Profile::open(&self.root)
    }

    fn configured(&self, catalog: &Catalog) -> io::Result<Profile> {
        let mut p = self.open()?;
        let token = p.preview(catalog, 1, self.config())?.token.clone();
        p.apply(catalog, &token, |_| Ok(()))?;
        Ok(p)
    }
}

#[test]
fn folder_limits_keep_bindings_and_reject_stale_or_invalid_edits() -> io::Result<()> {
    let disk = Disk::new()?;
    let catalog = catalog(7)?;
    let mut p = disk.configured(&catalog)?;
    p.pause(&catalog, 2, "films", true)?;
    let path = disk.root.join("config.toml");
    let marker = fs::read(disk.films.join(MARKER))?;
    let unexpected = |_| -> io::Result<()> { panic!("unexpected save") };
    for (account, revision, name, kib) in [
        (7, 2, "films", None),
        (8, 3, "films", Some(1)),
        (7, 3, "films.mode", None),
        (7, 3, "films", Some(0)),
        (7, 3, "films", Some(1_048_577)),
    ] {
        assert!(
            p.set_folder_limit(account, revision, name, kib, unexpected)
                .is_err()
        );
    }
    p.set_folder_limit(7, 3, "films", None, unexpected)?;
    assert_eq!(fs::read_to_string(&path)?, disk.config());
    assert_eq!(p.current()?, (3, 100));

    let mut phases = Vec::new();
    p.set_folder_limit(7, 3, "films", Some(25), |phase| {
        phases.push(phase);
        Ok(())
    })?;
    use SavePhase::{Checked, Exchanged, Staged};
    assert_eq!(phases, [Staged, Checked, Exchanged]);
    drop(p);
    let mut p = disk.open()?;
    let (_, states) = p.folders(&catalog)?;
    assert!(states[0].paused);
    assert_eq!(states[0].pair.download_limit_kib, Some(25));
    assert_eq!(states[1].pair.download_limit_kib, Some(42));
    assert_eq!(fs::read(disk.films.join(MARKER))?, marker);
    p.set_folder_limit(7, 4, "films", None, |_| Ok(()))?;
    assert_eq!(fs::read_to_string(&path)?, disk.config());

    let manual = disk.config().replace("kib = 42", "kib = 43");
    fs::write(&path, &manual)?;
    let stale = p.set_folder_limit(7, 5, "music", Some(99), unexpected);
    assert_eq!(stale.unwrap_err().to_string(), sync_core::limit::STALE);
    assert_eq!(fs::read_to_string(path)?, manual);
    Ok(())
}

#[test]
fn a_last_known_path_can_be_shown_but_cannot_authorize_a_resume() -> io::Result<()> {
    let disk = Disk::new()?;
    let full = catalog(7)?;
    let mut profile = disk.configured(&full)?;
    profile.pause(&full, 2, "films", true)?;
    let missing = || -> io::Result<Catalog> {
        Ok(Catalog::new(7, [entry(2, 0, "Music", true)])?
            .with_unknown([(FileId::new(1), Some("Cannot check Films".into()))]))
    };
    let mut first = missing()?;
    first.keep(&full);
    let mut next = missing()?;
    next.keep(&first);
    let films = profile.folders(&next)?.1.remove(0);
    assert!(films.paused);
    assert_eq!(films.remote_path, Some(PathBuf::from("/Films")));
    assert!(profile.pause(&next, 3, "films", false).is_err());
    let mut other_missing = Catalog::new(7, [entry(1, 0, "Films", true)])?
        .with_unknown([(FileId::new(2), Some("Cannot check Music".into()))]);
    other_missing.keep(&full);
    assert!(profile.pause(&other_missing, 3, "films", false).is_err());
    assert!(next.choices(0, None)?.all(|(id, _)| id != 1));
    assert!(next.choices(1, None).is_err());
    assert!(next.clone().with_complete_trees(&[FileId::new(1)]).is_err());
    let mut nested = Catalog::new(7, [entry(2, 0, "Music", true), entry(1, 2, "Films", true)])?
        .with_complete_trees(&[FileId::new(2)])?
        .with_unknown([(FileId::new(1), Some("Cannot check Films".into()))]);
    nested.keep(&full);
    let films = profile.folders(&nested)?.1.remove(0);
    assert_eq!(films.remote_path, Some("/Music/Films".into()));
    assert!(profile.plan(&nested, "music").is_err());
    let mut other = missing()?;
    other.keep(&catalog(8)?);
    assert!(profile.folders(&other)?.1[0].remote_path.is_none());
    next.forget(1);
    assert!(profile.folders(&next)?.1[0].remote_path.is_none());
    Ok(())
}

#[test]
fn excluded_subtree_reserves_its_name_against_a_remote_file() -> io::Result<()> {
    let disk = Disk::new()?;
    let profile = disk.configured(&catalog(7)?)?;
    let remote = Catalog::new(
        7,
        [
            entry(1, 0, "Films", true),
            entry(2, 0, "Music", true),
            entry(3, 1, "Extras", true),
            entry(8, 3, "cache", false),
        ],
    )?
    .with_complete_trees(&[FileId::new(1)])?;
    let expected = [PlanItem {
        path: "Extras/cache-8".into(),
        remote: Some(8),
        action: Action::Unlisted,
    }];
    assert_eq!(profile.plan(&remote, "films")?, expected);
    assert_eq!(profile.plan(&remote, "films")?, expected);
    assert_eq!(
        fs::read(disk.films.join("Extras/cache/preview.jpg"))?,
        b"original"
    );
    assert!(!disk.films.join("Extras/cache-8").try_exists()?);
    Ok(())
}

/// Plan again until every existing file has been read.
fn settled(profile: &Profile, full: &Catalog, pair: &str) -> io::Result<Vec<PlanItem>> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let plan = profile.plan(full, pair)?;
        if plan.iter().all(|item| item.action != Action::Checking) {
            return Ok(plan);
        }
        assert!(Instant::now() < deadline, "{} items", plan.len());
        thread::sleep(Duration::from_millis(5));
    }
}

/// Wait until the database holds the results of `count` files.
fn saved(disk: &Disk, count: u64) -> io::Result<()> {
    let db = Connection::open(disk.root.join("runtime.sqlite")).map_err(io::Error::other)?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let query = "SELECT count(*) FROM digests";
        let found = db.query_row(query, [], |row| row.get::<_, u64>(0));
        if found.as_ref().is_ok_and(|found| *found == count) {
            return Ok(());
        }
        assert!(Instant::now() < deadline, "{found:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_finished_file_is_saved_before_a_large_one_is_read() -> io::Result<()> {
    let disk = Disk::new()?;
    let size = 1 << 40;
    let mut full = Catalog::new(
        7,
        [
            entry(1, 0, "Films", true),
            entry(2, 0, "Music", true),
            entry(6, 2, "Static Bloom.flac", false),
            Entry {
                version: Some(Version { size, crc32: 0 }),
                ..entry(8, 2, "large", false)
            },
        ],
    )?
    .with_complete_trees(&[FileId::new(1), FileId::new(2)])?;
    full.verify_bytes(6, b"music")?;
    fs::File::create(disk.music.join("large"))?.set_len(size)?;
    let profile = disk.configured(&full)?;
    let plan = profile.plan(&full, "music")?;
    assert!(plan.iter().all(|item| item.action == Action::Checking));
    saved(&disk, 1)?;
    let start = Instant::now();
    drop(profile);
    assert!(start.elapsed() < Duration::from_secs(5));
    Ok(())
}

#[test]
fn changing_one_folder_pair_keeps_the_reads_of_another() -> io::Result<()> {
    let disk = Disk::new()?;
    let mut full = catalog(7)?.with_complete_trees(&[FileId::new(1), FileId::new(2)])?;
    full.verify_bytes(6, b"music")?;
    let mut profile = disk.configured(&full)?;
    profile.stop(true)?;
    assert_eq!(profile.plan(&full, "music")?[0].action, Action::Checking);
    let moved = disk.films.with_file_name("Moved");
    fs::create_dir(&moved)?;
    let config = disk
        .config()
        .replace(&format!("{:?}", disk.films), &format!("{moved:?}"));
    let token = profile.preview(&full, 2, config)?.token.clone();
    profile.apply(&full, &token, |_| Ok(()))?;
    profile.stop(false)?;
    saved(&disk, 1)
}

#[test]
fn failing_saves_do_not_slow_reading() -> io::Result<()> {
    let disk = Disk::new()?;
    let files = 1_000;
    let listed = (0..files).map(|index| entry(100 + index, 2, &format!("{index}.srt"), false));
    let folders = [entry(1, 0, "Films", true), entry(2, 0, "Music", true)];
    let mut full = Catalog::new(7, folders.into_iter().chain(listed))?
        .with_complete_trees(&[FileId::new(1), FileId::new(2)])?;
    for index in 0..files {
        full.verify_bytes(100 + index, b"text")?;
        fs::write(disk.music.join(format!("{index}.srt")), b"text")?;
    }
    let profile = disk.configured(&full)?;
    let db = Connection::open(disk.root.join("runtime.sqlite")).map_err(io::Error::other)?;
    db.execute_batch("BEGIN; SELECT count(*) FROM digests;")
        .map_err(io::Error::other)?;
    settled(&profile, &full, "music")?;
    db.execute_batch("COMMIT").map_err(io::Error::other)?;
    saved(&disk, files)
}

#[test]
fn pausing_a_folder_pair_drops_its_reads_until_the_next_plan() -> io::Result<()> {
    let disk = Disk::new()?;
    let mut full = catalog(7)?.with_complete_trees(&[FileId::new(1), FileId::new(2)])?;
    full.verify_bytes(6, b"music")?;
    let mut profile = disk.configured(&full)?;
    profile.stop(true)?;
    assert_eq!(profile.plan(&full, "music")?[0].action, Action::Checking);
    profile.pause(&full, 2, "music", true)?;
    profile.stop(false)?;
    thread::sleep(Duration::from_millis(300));
    profile.pause(&full, 3, "music", false)?;
    assert_eq!(profile.plan(&full, "music")?[0].action, Action::Checking);
    saved(&disk, 1)
}

#[test]
fn an_existing_file_is_synced_only_when_its_bytes_match_the_listed_version() -> io::Result<()> {
    let disk = Disk::new()?;
    let mut full = catalog(7)?.with_complete_trees(&[FileId::new(1), FileId::new(2)])?;
    let profile = disk.configured(&full)?;
    let target = disk.music.join("Static Bloom.flac");
    assert_eq!(profile.plan(&full, "music")?[0].action, Action::Conflict);
    full.verify_bytes(6, b"music")?;
    assert_eq!(settled(&profile, &full, "music")?, []);
    fs::write(&target, b"other")?;
    assert_eq!(profile.plan(&full, "music")?[0].action, Action::Checking);
    assert_eq!(
        settled(&profile, &full, "music")?[0].action,
        Action::Conflict
    );
    fs::write(&target, b"longer")?;
    assert_eq!(profile.plan(&full, "music")?[0].action, Action::Conflict);
    assert_eq!(fs::read(target)?, b"longer");
    Ok(())
}

#[test]
fn stop_holds_reading_and_a_restart_keeps_what_was_read() -> io::Result<()> {
    let disk = Disk::new()?;
    let mut full = catalog(7)?.with_complete_trees(&[FileId::new(1), FileId::new(2)])?;
    full.verify_bytes(6, b"music")?;
    let profile = disk.configured(&full)?;
    profile.stop(true)?;
    let checking = |profile: &Profile| -> io::Result<bool> {
        let plan = profile.plan(&full, "music")?;
        Ok(plan.iter().any(|item| item.action == Action::Checking))
    };
    assert!(checking(&profile)?);
    drop(profile);
    let profile = Profile::open(&disk.root)?;
    assert!(checking(&profile)?);
    thread::sleep(Duration::from_millis(300));
    assert!(checking(&profile)?);
    profile.stop(false)?;
    assert_eq!(settled(&profile, &full, "music")?, []);
    profile.stop(true)?;
    drop(profile);
    let profile = Profile::open(&disk.root)?;
    assert_eq!(profile.plan(&full, "music")?, []);
    let target = disk.music.join("Static Bloom.flac");
    let before = fs::metadata(&target)?.modified()?;
    fs::write(&target, b"other")?;
    fs::File::options()
        .write(true)
        .open(&target)?
        .set_modified(before)?;
    assert!(checking(&profile)?);
    Ok(())
}

#[test]
fn a_file_that_cannot_be_read_is_a_conflict_until_it_changes_or_start() -> io::Result<()> {
    let disk = Disk::new()?;
    let mut full = catalog(7)?.with_complete_trees(&[FileId::new(1), FileId::new(2)])?;
    full.verify_bytes(6, b"music")?;
    let profile = disk.configured(&full)?;
    let target = disk.music.join("Static Bloom.flac");
    fs::set_permissions(&target, fs::Permissions::from_mode(0o000))?;
    if fs::read(&target).is_ok() {
        return Ok(());
    }
    assert_eq!(
        settled(&profile, &full, "music")?[0].action,
        Action::Conflict
    );
    profile.stop(true)?;
    profile.stop(false)?;
    assert_eq!(profile.plan(&full, "music")?[0].action, Action::Checking);
    assert_eq!(
        settled(&profile, &full, "music")?[0].action,
        Action::Conflict
    );
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;
    assert_eq!(profile.plan(&full, "music")?[0].action, Action::Checking);
    saved(&disk, 1)?;
    assert_eq!(profile.plan(&full, "music")?, []);
    Ok(())
}

#[test]
fn matching_requires_a_unique_local_file_and_remote_name() -> io::Result<()> {
    let disk = Disk::new()?;
    let mut full = catalog(7)?.with_complete_trees(&[FileId::new(1), FileId::new(2)])?;
    let profile = disk.configured(&full)?;
    let track = disk.music.join("Static Bloom.flac");
    full.verify_bytes(6, b"music")?;
    let alias = disk.root.with_file_name("another-copy");
    fs::hard_link(&track, &alias)?;
    assert_eq!(profile.plan(&full, "music")?[0].action, Action::Conflict);
    fs::remove_file(alias)?;
    let mut duplicate = Catalog::new(
        7,
        [
            entry(1, 0, "Films", true),
            entry(2, 0, "Music", true),
            entry(6, 2, "Static Bloom.flac", false),
            entry(8, 2, "Static Bloom.flac", false),
        ],
    )?
    .with_complete_trees(&[FileId::new(1), FileId::new(2)])?;
    duplicate.verify_bytes(6, b"music")?;
    let plan = profile.plan(&duplicate, "music")?;
    assert_eq!(plan.len(), 2);
    assert!(plan.iter().all(|item| item.action == Action::Conflict));
    Ok(())
}

#[test]
fn nested_first_match_checks_the_correct_directory() -> io::Result<()> {
    let disk = Disk::new()?;
    let mut full = Catalog::new(
        7,
        [
            entry(1, 0, "Films", true),
            entry(2, 0, "Music", true),
            entry(3, 1, "Extras", true),
            entry(4, 3, "movie", false),
            entry(6, 2, "Static Bloom.flac", false),
            entry(8, 2, "live", true),
            entry(9, 8, "movie", false),
        ],
    )?
    .with_complete_trees(&[FileId::new(1), FileId::new(2)])?;
    let profile = disk.configured(&full)?;
    fs::create_dir(disk.music.join("live"))?;
    full.verify_bytes(6, b"music")?;
    for (id, pair, folder) in [
        (4, "films", disk.films.join("Extras")),
        (9, "music", disk.music.join("live")),
    ] {
        full.verify_bytes(id, b"match")?;
        let path = folder.join("movie");
        fs::write(&path, b"match")?;
        assert_eq!(settled(&profile, &full, pair)?, []);
        fs::write(&path, b"moved")?;
        assert_eq!(settled(&profile, &full, pair)?[0].action, Action::Conflict);
    }
    Ok(())
}

#[test]
fn plan_needs_a_complete_tree_and_the_bound_root_for_just_this_pair() -> io::Result<()> {
    let disk = Disk::new()?;
    let partial = catalog(7)?;
    let mut profile = disk.configured(&partial)?;
    assert!(profile.plan(&partial, "films").is_err());
    let full = catalog(7)?.with_complete_trees(&[FileId::new(1), FileId::new(2)])?;
    fs::write(disk.films.join("local"), "only here")?;
    assert_eq!(profile.plan(&full, "films")?, []);
    fs::create_dir(disk.music.join("live"))?;
    fs::write(disk.music.join("live/track"), b"track")?;
    let expected = [
        PlanItem {
            path: "Static Bloom.flac".into(),
            remote: Some(6),
            action: Action::Conflict,
        },
        PlanItem {
            path: "live".into(),
            remote: None,
            action: Action::Upload,
        },
        PlanItem {
            path: "live/track".into(),
            remote: None,
            action: Action::Upload,
        },
    ];
    assert_eq!(profile.plan(&full, "music")?, expected);
    let away = disk.root.with_file_name("away");
    fs::rename(&disk.films, &away)?;
    fs::create_dir(&disk.films)?;
    fs::copy(away.join(MARKER), disk.films.join(MARKER))?;
    assert!(profile.plan(&full, "films").is_err());
    assert_eq!(fs::read_dir(&disk.films)?.count(), 1);
    assert_eq!(profile.plan(&full, "music")?, expected);
    profile.pause(&full, 2, "music", true)?;
    assert!(profile.plan(&full, "music").is_err());
    Ok(())
}

#[test]
fn preview_is_read_only_and_filters_keep_both_observations_across_restart() -> io::Result<()> {
    let disk = Disk::new()?;
    let remote = catalog(7)?;
    let mut p = disk.open()?;
    let proposal = p.preview(&remote, 1, disk.config())?;
    let selected = |preview: &sync_core::folders::Preview| {
        preview
            .observations
            .iter()
            .map(|o| (o.path.clone(), o.remote_id, o.excluded))
            .collect::<Vec<_>>()
    };
    let before = selected(&proposal.preview);
    for (path, id, excluded) in [
        ("Extras/cache", None, true),
        ("Extras/cache", Some(4), true),
        ("Static Bloom.flac", None, false),
        ("Static Bloom.flac", Some(6), false),
        (".DS_Store", None, true),
    ] {
        assert!(
            before.contains(&(path.into(), id, excluded)),
            "{path} {id:?}"
        );
    }
    assert!(!disk.films.join(MARKER).try_exists()?);
    let token = proposal.token.clone();
    p.apply(&remote, &token, |_| Ok(()))?;
    assert!(p.apply(&remote, &token, |_| Ok(())).is_err());
    p.pause(&remote, 2, "music", true)?;
    drop(p);
    let mut p = disk.open()?;
    assert_eq!(p.current()?, (3, 100));
    let (_, states) = p.folders(&remote)?;
    assert_eq!(states[0].pair.mode, Mode::Download);
    assert!(!states[0].paused);
    assert!(states[1].paused);
    assert_eq!(states[1].pair.mode, Mode::TwoWay);
    assert_eq!(states[1].pair.download_limit_kib, Some(42));
    assert_eq!(
        selected(&p.preview(&remote, 3, disk.config())?.preview),
        before
    );
    let next = disk.config().replace("'**/cache/**'", "");
    let clean = p.preview(&remote, 3, next.clone())?;
    let after = selected(&clean.preview);
    assert!(
        !before
            .iter()
            .any(|(path, _, _)| path.ends_with("preview.jpg"))
    );
    assert!(clean.preview.observations.iter().all(|o| o.pair == "films"));
    for id in [None, Some(5)] {
        assert!(after.contains(&("Extras/cache/preview.jpg".into(), id, false)));
    }
    assert!(after.contains(&("Extras/cache/preview.tmp".into(), Some(7), true)));
    let token = clean.token.clone();
    p.apply(&remote, &token, |_| Ok(()))?;
    assert_eq!(fs::read_to_string(disk.root.join("config.toml"))?, next);
    assert_eq!(
        fs::read(disk.films.join("Extras/cache/preview.jpg"))?,
        b"original"
    );
    assert_eq!(
        fs::read(disk.films.join("Extras/cache/preview.tmp"))?,
        b"partial"
    );
    assert_eq!(fs::read(disk.music.join("Static Bloom.flac"))?, b"music");
    assert_eq!(p.folders(&remote)?.1[1], states[1]);
    Ok(())
}

#[test]
fn editing_music_preserves_the_missing_or_substituted_films_binding() -> io::Result<()> {
    let disk = Disk::new()?;
    let catalog = catalog(7)?;
    let original = disk.films.with_file_name("Original");
    let mut p = disk.configured(&catalog)?;
    p.pause(&catalog, 2, "films", true)?;
    let first = disk.config().replace("= 42", "= 43");
    let second = disk.config().replace("= 42", "= 44");
    fs::rename(&disk.films, &original)?;
    let preview = p.preview(&catalog, 3, first.clone())?;
    assert!(
        preview
            .preview
            .observations
            .iter()
            .all(|o| o.pair == "music")
    );
    let token = preview.token.clone();
    p.apply(&catalog, &token, |_| Ok(()))?;
    assert!(!disk.films.try_exists()?);
    fs::create_dir(&disk.films)?;
    symlink(&disk.music, disk.films.join("do-not-read"))?;
    let relocation = disk.films.with_file_name("Relocated");
    fs::create_dir(&relocation)?;
    for invalid in [
        first.clone(),
        first.replace("download'", "two-way'"),
        first.replace("Films", "Relocated"),
        first.replace("*.tmp", "*.part"),
        first.replace("**/cache/**", "cache"),
        first.replace("remote = 2", "remote = 3"),
        first.replace("Music", "Films"),
        first.replace("Music", "Original"),
    ] {
        assert!(
            p.preview(&catalog, 4, invalid.clone()).is_err(),
            "{invalid}"
        );
    }
    let token = p.preview(&catalog, 4, second.clone())?.token.clone();
    p.apply(&catalog, &token, |_| Ok(()))?;
    drop(p);
    let mut p = disk.open()?;
    let states = p.folders(&catalog)?.1;
    assert!(states[0].paused && states[0].unavailable.is_some());
    assert!(states[1].unavailable.is_none());
    assert_eq!(states[1].pair.download_limit_kib, Some(44));
    assert_eq!(fs::read_dir(&disk.films)?.count(), 1);
    assert!(!disk.films.join(MARKER).try_exists()?);
    assert_eq!(fs::read_to_string(disk.root.join("config.toml"))?, second);
    fs::remove_file(disk.films.join("do-not-read"))?;
    fs::remove_dir(&disk.films)?;
    fs::rename(original, &disk.films)?;
    let states = p.folders(&catalog)?.1;
    assert!(states[0].paused && states[0].unavailable.is_none());
    p.pause(&catalog, 5, "films", false)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Local {
    Original,
    Missing,
    Replacement,
}

#[test]
fn independent_edits_across_local_and_remote_loss_and_return() -> io::Result<()> {
    for local in [Local::Original, Local::Missing, Local::Replacement] {
        for remote_missing in [false, true] {
            verify_independent_edit(local, remote_missing)
                .unwrap_or_else(|e| panic!("{local:?}, remote missing: {remote_missing}: {e}"));
        }
    }
    Ok(())
}

fn verify_independent_edit(local: Local, remote_missing: bool) -> io::Result<()> {
    let disk = Disk::new()?;
    let listing = |films: Option<u64>| {
        let mut entries = vec![
            entry(2, 0, "Music", true),
            entry(6, 2, "Static Bloom.flac", false),
            entry(8, 0, "Other", true),
        ];
        if let Some(parent) = films {
            entries.push(entry(1, parent, "Films", true));
        }
        Catalog::new(7, entries)
    };
    let complete = listing(Some(0))?;
    let missing = listing(None)?;
    let nested = listing(Some(2))?;
    let active = if remote_missing { &missing } else { &complete };
    let healthy = local == Local::Original && !remote_missing;
    let mut p = disk.configured(&complete)?;
    p.pause(&complete, 2, "films", true)?;
    let original = p.folders(&complete)?.1.remove(0);
    let marker = fs::read(disk.films.join(MARKER))?;
    let held = disk.films.with_file_name("Original");
    let next = disk.films.with_file_name("Other");
    fs::create_dir(&next)?;
    if local != Local::Original {
        fs::rename(&disk.films, &held)?;
    }
    if local == Local::Replacement {
        fs::create_dir(&disk.films)?;
        fs::write(disk.films.join("untouched"), "replacement")?;
        fs::copy(held.join(MARKER), disk.films.join(MARKER))?;
    }
    let config = disk.config();
    let edit = config.replace("= 42", "= 43");
    let proposal = p.preview(active, 3, edit.clone())?;
    assert_eq!(proposal.preview.reviewed, ["music".into()].into());
    assert!(
        proposal
            .preview
            .observations
            .iter()
            .any(|o| o.remote_id == Some(6))
    );
    let stale = proposal.token.clone();
    assert!(p.apply(&nested, &stale, |_| Ok(())).is_err());
    for affected in [
        config.clone(),
        edit.replace("*.tmp", "*.part"),
        edit.replace("download'", "two-way'"),
        edit.replace("**/cache/**", "cache"),
        edit.replace("Films", "Other"),
        edit.replace("remote = 1", "remote = 8"),
    ] {
        assert_eq!(
            p.preview(active, 3, affected.clone()).is_ok(),
            healthy,
            "{local:?}, remote missing: {remote_missing}: {affected}"
        );
    }
    for independent in [
        edit.replace("Music", "Other"),
        edit.replace("remote = 2", "remote = 8"),
        format!("{edit}[folders.7.pairs.extra]\nlocal = {next:?}\nremote = 8\nmode = 'download'\n"),
    ] {
        assert_eq!(
            p.preview(active, 3, independent.clone()).is_ok(),
            local != Local::Replacement && !remote_missing,
            "{local:?}, remote missing: {remote_missing}: {independent}"
        );
    }
    for invalid in [
        edit.replace("remote = 2", "remote = 1"),
        edit.replace("remote = 2", "remote = 0"),
        edit.replace("Music", "Films/Extras"),
    ] {
        assert!(p.preview(active, 3, invalid.clone()).is_err(), "{invalid}");
    }
    let token = p.preview(active, 3, edit.clone())?.token.clone();
    p.apply(active, &token, |_| Ok(()))?;
    drop(p);
    let mut p = disk.open()?;
    assert_eq!(p.current()?, (4, 100));
    assert_eq!(fs::read_to_string(disk.root.join("config.toml"))?, edit);
    let states = p.folders(active)?.1;
    assert!(states[0].paused);
    assert_eq!(states[0].unavailable.is_none(), healthy);
    assert_eq!(states[0].remote_path.is_none(), remote_missing);
    assert_eq!(states[0].pair, original.pair);
    assert!(states[1].unavailable.is_none());
    assert_eq!(states[1].pair.download_limit_kib, Some(43));
    if !healthy {
        assert!(p.pause(active, 4, "films", false).is_err());
    }
    assert!(!next.join(MARKER).try_exists()?);
    if local == Local::Replacement {
        assert_eq!(fs::read_dir(&disk.films)?.count(), 2);
        assert_eq!(fs::read(disk.films.join("untouched"))?, b"replacement");
        assert_eq!(fs::read(disk.films.join(MARKER))?, marker);
        fs::remove_file(disk.films.join(MARKER))?;
        fs::remove_file(disk.films.join("untouched"))?;
        fs::remove_dir(&disk.films)?;
    }
    if local != Local::Original {
        assert!(!disk.films.try_exists()?);
        fs::rename(held, &disk.films)?;
    }
    assert_eq!(fs::read(disk.films.join(MARKER))?, marker);
    for status in p.folders(&nested)?.1 {
        let reason = status.unavailable.expect("overlap on return");
        assert!(
            reason.contains("music") && reason.contains("films"),
            "{reason}"
        );
        assert!(p.pause(&nested, 4, &status.name, false).is_err());
    }
    assert!(p.preview(&nested, 4, config).is_err());
    assert_eq!(p.folders(&complete)?.1[0], original);
    p.pause(&complete, 4, "films", false)?;
    Ok(())
}

#[test]
fn case_alias_below_a_replacement_cannot_acquire_a_marker() -> io::Result<()> {
    let disk = Disk::new()?;
    if !disk.films.with_file_name("fILMS").try_exists()? {
        return Ok(());
    }
    let remote = catalog(7)?;
    let mut p = disk.configured(&remote)?;
    fs::rename(&disk.films, disk.films.with_file_name("Original"))?;
    fs::create_dir_all(disk.films.join("Extras"))?;
    let config = disk.config().replace("Music", "fILMS/Extras");
    assert!(p.preview(&remote, 2, config).is_err());
    assert_eq!(fs::read_dir(disk.films.join("Extras"))?.count(), 0);
    Ok(())
}

#[test]
fn only_edited_pairs_are_reviewed_again() -> io::Result<()> {
    let disk = Disk::new()?;
    let catalog = catalog(7)?;
    let mut p = disk.configured(&catalog)?;
    for i in 0..550 {
        fs::write(disk.films.join(format!("{i}-{}", "x".repeat(190))), [])?;
    }
    let config = disk.config();
    let mut films = |config: String| -> io::Result<(String, usize)> {
        let proposal = p.preview(&catalog, 2, config)?;
        let items = proposal.preview.observations.iter();
        let count = items.filter(|item| item.pair == "films").count();
        Ok((proposal.token.clone(), count))
    };
    assert!(films(config.replace("*.tmp", "*.part"))?.1 >= 550);
    let (token, count) = films(config.replace("= 42", "= 43"))?;
    assert_eq!(count, 0);
    p.apply(&catalog, &token, |_| Ok(()))?;
    assert_eq!(p.folders(&catalog)?.1[1].pair.download_limit_kib, Some(43));
    Ok(())
}

#[test]
fn each_new_pair_has_its_own_local_limit_and_old_previews_make_room() -> io::Result<()> {
    let disk = Disk::new()?;
    let catalog = catalog(7)?;
    let mut p = disk.open()?;
    for i in 0..16_600 {
        fs::write(disk.films.join(format!("a{i}")), [])?;
        fs::write(disk.music.join(format!("a{i}")), [])?;
    }
    let mut preview = || {
        let proposal = p.preview(&catalog, 1, disk.config())?;
        Ok::<_, io::Error>(proposal.token.clone())
    };
    let tokens = [preview()?, preview()?];
    for i in 0..16_600 {
        fs::write(disk.films.join(format!("b{i}")), [])?;
    }
    let refused = preview().unwrap_err().to_string();
    assert!(refused.starts_with("films: "), "{refused}");
    assert!(refused.contains("There are more than 32,768 items here."));
    assert_eq!(
        tokens.map(|token| p.proposal(&token).is_some()),
        [false, true]
    );
    Ok(())
}

#[test]
fn an_unsafe_path_is_named_without_terminal_control_sequences() -> io::Result<()> {
    let disk = Disk::new()?;
    let remote = catalog(7)?;
    let mut p = disk.open()?;
    symlink(&disk.music, disk.films.join("Extras/unsafe\n\u{1b}[2J"))?;
    let err = p
        .preview(&remote, 1, disk.config())
        .err()
        .expect("symlink")
        .to_string();
    assert!(
        err.contains("films") && err.contains("Extras/unsafe"),
        "{err}"
    );
    assert!(!err.chars().any(char::is_control), "{err:?}");
    Ok(())
}

#[test]
fn excluded_subtrees_cannot_block_or_expand_a_preview() -> io::Result<()> {
    let disk = Disk::new()?;
    let remote = catalog(7)?;
    let mut p = disk.open()?;
    let cache = disk.films.join("Extras/cache");
    let link = cache.join("loop");
    symlink(&disk.films, &link)?;
    let socket = cache.join("socket");
    let _socket = UnixListener::bind(&socket)?;
    let deep = cache.join("deep");
    fs::create_dir_all(deep.join("a/".repeat(70)))?;
    let config = disk.config();
    let unfiltered = config.replace("'**/cache/**'", "");
    for pattern in ["**/cache/**", "**/cache", "Extras", "Extras/cache/**"] {
        let preview = p.preview(&remote, 1, config.replace("**/cache/**", pattern))?;
        let excluded = if pattern == "Extras" {
            "Extras"
        } else {
            "Extras/cache"
        };
        let paths = &preview.preview.observations;
        assert_eq!(
            paths
                .iter()
                .filter(|item| item.path == std::path::Path::new(excluded)
                    && item.excluded
                    && item.directory)
                .count(),
            2
        );
        assert!(
            !paths
                .iter()
                .any(|item| item.path.parent().is_some_and(|p| p.starts_with(excluded)))
        );
        assert!(
            paths
                .iter()
                .any(|item| item.pair == "music" && !item.excluded)
        );
    }
    fs::remove_dir_all(deep)?;
    assert!(p.preview(&remote, 1, unfiltered.clone()).is_err());
    fs::remove_file(&link)?;
    assert!(p.preview(&remote, 1, unfiltered.clone()).is_err());
    fs::remove_file(socket)?;
    symlink(&disk.music, link)?;
    assert!(p.preview(&remote, 1, unfiltered).is_err());
    assert!(!disk.music.join(MARKER).try_exists()?);
    Ok(())
}

#[test]
fn case_aliases_are_rejected_within_and_across_accounts_where_supported() -> io::Result<()> {
    let disk = Disk::new()?;
    let alias = disk.films.with_file_name("fILMS");
    if !alias.try_exists()? {
        return Ok(());
    }
    let remote = catalog(7)?;
    let mut p = disk.open()?;
    let config = disk.config();
    for alias in [alias.clone(), alias.join("Extras")] {
        let same = config.replace(&format!("{:?}", disk.music), &format!("{alias:?}"));
        let err = p.preview(&remote, 1, same).err().expect("local alias");
        assert!(err.to_string().contains("overlaps"));
    }
    drop(p);
    let mut p = disk.configured(&remote)?;
    let other = catalog(8)?;
    for alias in [alias.clone(), alias.join("Extras")] {
        let cross = format!(
            "{config}[folders.8.pairs.other]\nlocal = {alias:?}\nremote = 1\nmode = 'download'\n"
        );
        let err = p
            .preview(&other, 2, cross)
            .err()
            .expect("cross-account alias");
        assert!(err.to_string().contains("other accounts"));
    }
    Ok(())
}

fn films_on_drive() -> io::Result<Disk> {
    let mut disk = Disk::new()?;
    let drive = disk.films.with_file_name("Gig");
    fs::create_dir(&drive)?;
    let original = drive.join("Private");
    fs::rename(&disk.films, &original)?;
    disk.films = original;
    Ok(disk)
}

#[test]
fn another_accounts_replaced_parent_is_private() -> io::Result<()> {
    use sync_core::folders::{Forbidden, forbidden};

    let disk = films_on_drive()?;
    let drive = disk.films.parent().unwrap();
    let mut profile = disk.configured(&catalog(7)?)?;
    let other = catalog(8)?;
    let sibling = drive.join("Docs");
    let token = profile.add(&other, 2, &sibling)?.token;
    let away = drive.with_file_name("away");
    fs::rename(drive, &away)?;
    fs::create_dir(drive)?;
    let why = "A shared parent folder changed. Restore the original folder or remove the pair before using this location.";
    for error in [
        profile.apply(&other, &token, |_| Ok(())).unwrap_err(),
        profile
            .add(&other, 2, &sibling)
            .err()
            .expect("replaced parent"),
    ] {
        assert_eq!(forbidden(&error), Some(&Forbidden::Contents(why.into())));
        assert_eq!(error.to_string(), format!("Music: {why}"));
    }
    assert_eq!(fs::read_dir(drive)?.count(), 0);
    fs::rename(&disk.music, &sibling)?;
    for path in [
        disk.films.join("inside"),
        away.join("Private/inside"),
        sibling.join("inside"),
    ] {
        let error = profile.add(&other, 2, &path).err().expect("overlap");
        assert_eq!(forbidden(&error), Some(&Forbidden::OtherAccount));
    }
    Ok(())
}

#[test]
fn another_accounts_replaced_parent_requires_the_original_marker() -> io::Result<()> {
    use sync_core::folders::{Forbidden, forbidden};

    let disk = films_on_drive()?;
    let drive = disk.films.parent().unwrap();
    let mut profile = disk.configured(&catalog(7)?)?;
    let other = catalog(8)?;
    let sibling = drive.join("Docs");
    let away = drive.with_file_name("away");
    fs::rename(drive, &away)?;
    fs::create_dir(drive)?;
    fs::rename(away.join("Private"), &disk.films)?;
    let token = profile.add(&other, 2, &sibling)?.token;
    fs::remove_file(disk.films.join(MARKER))?;
    for error in [
        profile.apply(&other, &token, |_| Ok(())).unwrap_err(),
        profile.add(&other, 2, &sibling).err().expect("lost marker"),
    ] {
        assert!(matches!(forbidden(&error), Some(Forbidden::Contents(_))));
    }
    assert!(!sibling.try_exists()?);
    Ok(())
}

#[test]
fn copied_markers_and_moved_identities_cannot_alias_a_saved_pair() -> io::Result<()> {
    let disk = Disk::new()?;
    let remote = catalog(7)?;
    let mut p = disk.configured(&remote)?;
    let other = disk.films.with_file_name("Other");
    fs::create_dir(&other)?;
    fs::copy(disk.films.join(MARKER), other.join(MARKER))?;
    let config = disk.config();
    let same = config.replace("Music", "Other");
    let cross = format!(
        "{config}[folders.8.pairs.other]\nlocal = {other:?}\nremote = 1\nmode = 'download'\n"
    );
    assert!(p.preview(&remote, 2, same).is_err());
    assert!(p.preview(&catalog(8)?, 2, cross.clone()).is_err());
    fs::remove_file(other.join(MARKER))?;
    fs::remove_dir(&other)?;
    fs::rename(&disk.films, &other)?;
    fs::rename(other.join(MARKER), other.join("held"))?;
    assert!(p.preview(&catalog(8)?, 2, cross).is_err());
    assert!(!other.join(MARKER).try_exists()?);
    Ok(())
}

#[test]
fn replacing_a_root_at_the_same_path_requires_separate_removal_and_confirmation() -> io::Result<()>
{
    let disk = Disk::new()?;
    let remote = catalog(7)?;
    let mut p = disk.configured(&remote)?;
    fs::rename(&disk.films, disk.films.with_file_name("Original"))?;
    fs::create_dir(&disk.films)?;
    assert!(p.preview(&remote, 2, disk.config()).is_err());
    let remove = p.preview(&remote, 2, BASE.to_owned())?.token.clone();
    assert!(p.preview(&remote, 2, disk.config()).is_err());
    p.apply(&remote, &remove, |_| Ok(()))?;
    let replace = p.preview(&remote, 3, disk.config())?.token.clone();
    assert!(!disk.films.join(MARKER).try_exists()?);
    p.apply(&remote, &replace, |_| Ok(()))?;
    assert!(disk.films.join(MARKER).is_file());
    assert!(p.folders(&remote)?.1[0].unavailable.is_none());
    Ok(())
}

#[test]
fn reject_bad_settings_and_overlaps_before_marking_either_root() -> io::Result<()> {
    let disk = Disk::new()?;
    let mut p = disk.open()?;
    let remote = catalog(7)?;
    let config = disk.config();
    for invalid in [
        config.replace("*.tmp", "["),
        config.replace("**/cache/**", "../cache"),
        config.replace("mode = 'download'", ""),
        config.replace("two-way", "upload"),
        config.replace("remote = 2", "remote = 5"),
        config.replace("remote = 2", "remote = 99"),
        config.replace("folders.7", "folders.8"),
        config.replace("42", "0"),
        config.replace("Music", "profile"),
    ] {
        assert!(p.preview(&remote, 1, invalid.clone()).is_err(), "{invalid}");
    }
    for conflict in [
        config.replace("Music", "Films"),
        config.replace("Music", "Films/Extras"),
        config.replace("remote = 2", "remote = 1"),
        config.replace("remote = 2", "remote = 3"),
        config.replace("remote = 1", "remote = 0"),
    ] {
        let error = p
            .preview(&remote, 1, conflict)
            .err()
            .expect("conflict")
            .to_string();
        assert!(
            error.contains("films") && error.contains("music"),
            "{error}"
        );
    }
    assert!(!disk.films.join(MARKER).try_exists()?);
    assert!(!disk.music.join(MARKER).try_exists()?);
    assert_eq!(fs::read_to_string(disk.root.join("config.toml"))?, BASE);
    assert!(Catalog::new(7, [entry(1, 0, "A", true), entry(1, 0, "B", true)]).is_err());
    assert!(Catalog::new(7, [entry(1, 2, "orphan", true)]).is_err());
    for (name, path) in [
        ("../escape", "/.._escape"),
        ("/etc", "/_etc"),
        ("..", "/_"),
        (".", "/_"),
        ("", "/_"),
        ("a\n\u{1b}b", "/a__b"),
    ] {
        let listed = Catalog::new(7, [entry(1, 0, name, true)])?;
        let mut folders = listed.directories();
        let file = format!("/{}", listed_name(FileId::new(1), name, false));
        assert_eq!(file, path, "{name:?}");
        let path = PathBuf::from(format!("{path}-1"));
        assert_eq!(folders.nth(1), Some((1, path.as_path())), "{name:?}");
    }
    Ok(())
}

#[test]
fn a_very_long_name_is_cut_between_characters() {
    let id = FileId::new(12);
    let longest = "n".repeat(4096);
    for directory in [false, true] {
        assert_eq!(listed_name(id, &longest, directory), longest);
    }
    assert_eq!(listed_name(id, &format!("{longest}n"), false), longest);
    let wide = format!("{}\u{e9}", "n".repeat(4095));
    assert_eq!(listed_name(id, &wide, false), longest[1..]);
    let folder = listed_name(id, &wide, true);
    assert_eq!(folder, format!("{}-12", "n".repeat(252)));
}

/// 1,000 nested folders with 6,000 files in the last one.
#[test]
fn a_deep_library_costs_no_more_than_its_items() -> io::Result<()> {
    let disk = Disk::new()?;
    let nested = (10..1_010).map(|id| entry(id, if id == 10 { 1 } else { id - 1 }, "d", true));
    let files = (2_000..8_000).map(|id| entry(id, 1_009, &format!("f{id}"), false));
    let top = [entry(1, 0, "Films", true), entry(2, 0, "Music", true)];
    let library = Catalog::new(7, top.into_iter().chain(nested).chain(files))?
        .with_complete_trees(&[FileId::new(1), FileId::new(2)])?;
    let start = Instant::now();
    let profile = disk.configured(&library)?;
    let previewed = start.elapsed();
    let plan = profile.plan(&library, "films")?;
    println!(
        "preview {previewed:?}, plan {:?}",
        start.elapsed() - previewed
    );
    assert_eq!(plan.last().and_then(|item| item.remote), Some(73));
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "{:?}",
        start.elapsed()
    );
    Ok(())
}

#[test]
fn only_verified_originals_resume_and_unrelated_pairs_stay_available() -> io::Result<()> {
    let disk = Disk::new()?;
    let remote = catalog(7)?;
    let mut p = disk.configured(&remote)?;
    let original = disk.films.with_file_name("original");
    let marker = disk.films.join(MARKER);
    let held = disk.films.join("held");
    let unavailable = |p: &mut Profile| -> io::Result<()> {
        let (_, states) = p.folders(&remote)?;
        assert!(states[0].unavailable.is_some());
        assert!(states[1].unavailable.is_none() && !states[1].paused);
        assert!(p.pause(&remote, 2, "films", false).is_err());
        Ok(())
    };
    fs::rename(&disk.films, &original)?;
    unavailable(&mut p)?;
    assert!(!disk.films.try_exists()?);
    fs::create_dir(&disk.films)?;
    unavailable(&mut p)?;
    assert!(!marker.try_exists()?);
    fs::copy(original.join(MARKER), &marker)?;
    drop(p);
    let mut p = disk.open()?;
    unavailable(&mut p)?;
    assert!(p.preview(&remote, 2, disk.config()).is_err());
    fs::remove_file(&marker)?;
    fs::remove_dir(&disk.films)?;
    symlink(&original, &disk.films)?;
    unavailable(&mut p)?;
    assert!(
        p.folders(&remote)?.1[0]
            .unavailable
            .as_ref()
            .is_some_and(|s| s.contains("without symlinks"))
    );
    fs::remove_file(&disk.films)?;
    fs::rename(&original, &disk.films)?;
    fs::rename(&marker, &held)?;
    unavailable(&mut p)?;
    symlink(&held, &marker)?;
    unavailable(&mut p)?;
    assert!(
        p.folders(&remote)?.1[0]
            .unavailable
            .as_ref()
            .is_some_and(|s| s.contains("marker") && s.contains("symlink"))
    );
    fs::remove_file(&marker)?;
    fs::rename(&held, &marker)?;
    fs::set_permissions(&disk.films, fs::Permissions::from_mode(0o555))?;
    unavailable(&mut p)?;
    fs::set_permissions(&disk.films, fs::Permissions::from_mode(0o755))?;
    assert!(
        p.folders(&remote)?
            .1
            .iter()
            .all(|s| s.unavailable.is_none())
    );
    let moved = Catalog::new(7, [entry(1, 0, "Films", true), entry(2, 1, "Music", true)])?;
    assert!(p.folders(&moved)?.1.iter().all(|s| s.unavailable.is_some()));
    Ok(())
}

#[test]
fn account_change_and_stale_listing_invalidate_approval() -> io::Result<()> {
    let disk = Disk::new()?;
    let mut p = disk.open()?;
    let remote = catalog(7)?;
    for changed in [
        catalog(8)?,
        Catalog::new(7, [entry(1, 0, "A", true), entry(2, 0, "B", true)])?,
    ] {
        let token = p.preview(&remote, 1, disk.config())?.token.clone();
        assert!(p.apply(&changed, &token, |_| Ok(())).is_err());
    }
    let token = p.preview(&remote, 1, disk.config())?.token.clone();
    fs::write(disk.films.join("new"), "changed")?;
    assert!(p.apply(&remote, &token, |_| Ok(())).is_err());
    drop(p);
    let mut p = disk.configured(&remote)?;
    let account = catalog(8)?;
    assert!(p.folders(&account)?.1.is_empty());
    assert!(p.pause(&account, 2, "music", true).is_err());
    let mut both = disk.config();
    let overlap = format!(
        "{both}[folders.8.pairs.private]\nlocal = {:?}\nremote = 1\nmode = 'download'\n",
        disk.music
    );
    assert!(p.preview(&account, 2, overlap).is_err());
    let second = disk.music.with_file_name("Second");
    fs::create_dir(&second)?;
    both.push_str(&format!(
        "[folders.8.pairs.music]\nlocal = {second:?}\nremote = 2\nmode = 'download'\n"
    ));
    let token = p.preview(&account, 2, both)?.token.clone();
    p.apply(&account, &token, |_| Ok(()))?;
    p.pause(&account, 3, "music", true)?;
    drop(p);
    let p = disk.open()?;
    assert!(!p.folders(&remote)?.1[1].paused);
    assert!(p.folders(&account)?.1[0].paused);
    assert_eq!(p.folders(&account)?.1[0].pair.local, second);
    Ok(())
}

#[test]
fn competing_confirmations_and_root_replacement_in_every_order() -> io::Result<()> {
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let disk = Disk::new()?;
        let remote = catalog(7)?;
        let mut p = disk.open()?;
        let options = [
            disk.config(),
            disk.config().replace("pairs.films", "pairs.extras"),
        ];
        let tokens = [
            p.preview(&remote, 1, options[0].clone())?.token.clone(),
            p.preview(&remote, 1, options[1].clone())?.token.clone(),
        ];
        let mut accepted = Vec::new();
        for event in order {
            if event == 2 {
                fs::rename(&disk.films, disk.films.with_file_name("original"))?;
                fs::create_dir(&disk.films)?;
            } else if p.apply(&remote, &tokens[event], |_| Ok(())).is_ok() {
                accepted.push(event);
            }
        }
        drop(p);
        let p = disk.open()?;
        let saved = fs::read_to_string(disk.root.join("config.toml"))?;
        if order[0] == 2 {
            assert!(accepted.is_empty(), "{order:?}");
            assert_eq!(saved, BASE);
        } else {
            assert_eq!(accepted, [order[0]], "{order:?}");
            assert_eq!(saved, options[order[0]]);
            assert!(p.folders(&remote)?.1[0].unavailable.is_some());
        }
        assert_eq!(fs::read_dir(&disk.films)?.count(), 0);
    }
    Ok(())
}

#[test]
fn first_start_with_a_manual_config_requires_confirmation_before_binding() -> io::Result<()> {
    let disk = Disk::new()?;
    let config = disk.config();
    let path = disk.root.join("config.toml");
    fs::write(&path, &config)?;
    let remote = catalog(7)?;
    let mut profile = disk.open()?;
    assert!(profile.folders(&remote)?.1.is_empty());
    assert!(profile.refresh().is_err());
    assert!(!disk.films.join(MARKER).try_exists()?);
    let token = profile.preview(&remote, 1, config.clone())?.token.clone();
    profile.apply(&remote, &token, |_| Ok(()))?;
    drop(profile);
    let profile = disk.open()?;
    assert_eq!(profile.folders(&remote)?.1.len(), 2);
    assert_eq!(fs::read_to_string(path)?, config);
    Ok(())
}

#[test]
fn invalid_manual_rules_and_manual_relocations_wait_for_a_valid_preview() -> io::Result<()> {
    let disk = Disk::new()?;
    let remote = catalog(7)?;
    let mut p = disk.configured(&remote)?;
    let config = disk.root.join("config.toml");
    let invalid = disk.config().replace("*.tmp", "[");
    fs::write(&config, &invalid)?;
    assert!(p.refresh().is_err());
    assert!(p.preview(&remote, 2, invalid).is_err());
    assert_eq!(p.current()?, (2, 100));
    assert_eq!(p.folders(&remote)?.0.exclude, ["*.tmp"]);
    let next = disk.films.with_file_name("Other");
    fs::create_dir(&next)?;
    let proposed = disk.config().replace("Films", "Other");
    fs::write(&config, &proposed)?;
    assert!(p.refresh().is_err());
    let approval = p.preview(&remote, 2, proposed)?;
    assert_eq!(approval.preview.settings.pairs["films"].local, next);
    let token = approval.token.clone();
    assert_eq!(p.folders(&remote)?.1[0].pair.local, disk.films);
    assert!(!next.join(MARKER).try_exists()?);
    p.apply(&remote, &token, |_| Ok(()))?;
    assert_eq!(p.folders(&remote)?.1[0].pair.local, next);
    assert!(disk.films.join("Extras/cache/preview.jpg").is_file());
    Ok(())
}

#[test]
fn crash_and_root_swap_at_every_exchange_boundary_never_bind_the_replacement() -> io::Result<()> {
    use SavePhase::{Checked, Exchanged, Staged};
    for swap in [Some(Staged), Some(Checked), Some(Exchanged), None] {
        for crash in [Some(Staged), Some(Checked), Some(Exchanged), None] {
            let disk = Disk::new()?;
            let mut p = disk.open()?;
            let remote = catalog(7)?;
            let token = p.preview(&remote, 1, disk.config())?.token.clone();
            let mut swapped = false;
            let mut exchanged = false;
            let result = p.apply(&remote, &token, |phase| {
                exchanged |= phase == Exchanged;
                if swap == Some(phase) {
                    fs::rename(&disk.films, disk.films.with_file_name("original"))?;
                    fs::create_dir(&disk.films)?;
                    swapped = true;
                }
                if crash == Some(phase) {
                    return Err(io::Error::other("simulated process exit"));
                }
                Ok(())
            });
            assert_eq!(result.is_ok(), crash.is_none());
            drop(p);
            let mut p = disk.open()?;
            p.refresh()?;
            let statuses = p.folders(&remote)?.1;
            if exchanged {
                assert_eq!(p.current()?, (2, 100));
                assert_eq!(
                    statuses[0].unavailable.is_some(),
                    swapped,
                    "{swap:?} {crash:?}"
                );
                assert!(statuses[1].unavailable.is_none());
            } else {
                assert_eq!(p.current()?, (1, 100));
                assert!(statuses.is_empty());
            }
            if swapped {
                assert_eq!(fs::read_dir(&disk.films)?.count(), 0);
            }
        }
    }
    Ok(())
}
