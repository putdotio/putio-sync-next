#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, io, thread};
use sync_client::{Addition, Amount, Answer, Command, Found, Refusal, Removal, Skipped};
use sync_lab::{ACCOUNT, Daemon, Lab, Library, Link};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const EVERY: Duration = Duration::from_millis(400);
const EXPIRED: &str =
    "Preview expired. Something changed after it, so nothing was applied. Run the command again.";

fn answer(daemon: &Daemon, command: Command) -> io::Result<Answer> {
    let answer = daemon.call(command)?.answer;
    answer.ok_or_else(|| io::Error::other("The daemon gave no answer."))
}

fn find(daemon: &Daemon, path: &str) -> io::Result<Found> {
    match answer(daemon, Command::Find { path: path.into() })? {
        Answer::Found(found) => Ok(found),
        other => Err(io::Error::other(format!("{other:?}"))),
    }
}

fn ask(daemon: &Daemon, remote: u64, local: &Path) -> io::Result<Answer> {
    let (account, local) = (ACCOUNT, local.to_owned());
    answer(
        daemon,
        Command::Add {
            account,
            remote,
            local,
        },
    )
}

fn add(daemon: &Daemon, remote: u64, local: &Path) -> io::Result<Addition> {
    match ask(daemon, remote, local)? {
        Answer::Add(addition) => Ok(addition),
        other => Err(io::Error::other(format!("{other:?}"))),
    }
}

fn refused(daemon: &Daemon, remote: u64, local: &Path) -> io::Result<Refusal> {
    match ask(daemon, remote, local)? {
        Answer::Refused(refusal) => Ok(refusal),
        other => Err(io::Error::other(format!("{other:?}"))),
    }
}

fn remove(daemon: &Daemon, name: &str) -> io::Result<Answer> {
    let (account, name) = (ACCOUNT, name.into());
    answer(daemon, Command::Remove { account, name })
}

fn apply(daemon: &Daemon, token: &str) -> io::Result<()> {
    let token = token.to_owned();
    daemon.call(Command::Apply { token }).map(drop)
}

fn end(daemon: &Daemon, name: &str) -> io::Result<()> {
    match remove(daemon, name)? {
        Answer::Remove(Removal { token, .. }) => apply(daemon, &token),
        other => Err(io::Error::other(format!("{other:?}"))),
    }
}

/// The pairs after the first look at put.io.
fn pairs(daemon: &Daemon) -> io::Result<Vec<String>> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let snapshot = daemon.call(Command::Snapshot)?;
        if let Some(folders) = snapshot.folders {
            return Ok(folders.pairs.into_iter().map(|pair| pair.name).collect());
        }
        if Instant::now() > deadline {
            return Err(io::Error::other(format!("{:?}", snapshot.warning)));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn config(lab: &Lab) -> PathBuf {
    lab.profile().join("config.toml")
}

fn wait(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(40);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn amount(files: u64, bytes: u64) -> Amount {
    Amount { files, bytes }
}

#[test]
fn a_path_finds_its_folder_with_one_request_for_each_level() -> io::Result<()> {
    let mut library = Library::new(22);
    let movies = library.folder(0, "Movies");
    let old = library.folder(movies, "Old ones");
    library.file(movies, "a.mkv", 3);
    library.folder(0, "Twice");
    library.folder(0, "Twice");
    let odd = library.folder(0, "AC/DC");
    let lab = Lab::new(DAEMON, library)?;
    let daemon = lab.headless(&lab.cloud.token())?;
    lab.cloud.take_requests();

    let path = PathBuf::from("/Movies/Old ones");
    let expected = Found::Folder { id: old, path };
    assert_eq!(find(&daemon, "/Movies/Old ones")?, expected);
    let requests = lab.cloud.take_requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    for (request, parent) in requests.iter().zip([0, movies]) {
        let list = format!("GET /v2/files/list?parent_id={parent}&");
        assert!(request.starts_with(&list), "{request}");
    }
    assert_eq!(find(&daemon, "Movies//Old ones/")?, expected);
    let root = Found::Folder {
        id: 0,
        path: "/".into(),
    };
    assert_eq!(find(&daemon, "/")?, root);

    let missing = |path: &str, near: &[&str]| Found::Missing {
        path: path.into(),
        near: near.iter().map(ToString::to_string).collect(),
    };
    for (path, expected) in [
        ("/Moveis", missing("/Moveis", &["Movies"])),
        ("/movies/Old ones", missing("/movies", &["Movies"])),
        ("/Movies/New/x", missing("/Movies/New", &[])),
        ("/Movies/..", missing("/Movies/..", &[])),
        (
            "/Movies/a.mkv",
            Found::File {
                path: "/Movies/a.mkv".into(),
            },
        ),
        (
            "/Twice/x",
            Found::Ambiguous {
                path: "/Twice".into(),
            },
        ),
    ] {
        assert_eq!(find(&daemon, path)?, expected);
    }
    let shown = format!("AC_DC-{odd}");
    let path = PathBuf::from(format!("/{shown}"));
    assert_eq!(find(&daemon, &shown)?, Found::Folder { id: odd, path });
    let requests = lab.cloud.take_requests();
    assert!(!requests.iter().any(|line| line.contains("parent_id=-1")));
    Ok(())
}

#[test]
fn an_added_folder_arrives_and_a_removed_one_keeps_both_copies() -> io::Result<()> {
    let mut library = Library::new(23);
    let movies = library.folder(0, "Mövies");
    let sub = library.folder(movies, "Sub");
    let first = library.file(movies, "a.mkv", 300);
    let second = library.file(sub, "b.mkv", 50);
    let bytes = [library.bytes(first)?, library.bytes(second)?];
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let home = lab.local("home")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let original = "# my settings\ndownload_limit_kib = 1048576 # fast\n";
    fs::write(config(&lab), original)?;

    let Found::Folder { id, .. } = find(&daemon, "/Mövies")? else {
        panic!("not found")
    };
    let local = home.join("Media/Movies");
    let added = add(&daemon, id, &local)?;
    assert!(added.create && added.fits && added.free > 350);
    assert_eq!((added.name.as_str(), &added.local), ("Movies", &local));
    assert_eq!(added.remote_path, Path::new("/Mövies"));
    assert_eq!(
        (added.total, added.download),
        (amount(2, 350), amount(2, 350))
    );
    assert_eq!(
        (added.present, added.skipped),
        (Amount::default(), Vec::new())
    );
    assert!(!home.join("Media").exists());
    assert_eq!(fs::read_to_string(config(&lab))?, original);

    apply(&daemon, &added.token)?;
    let settings = fs::read_to_string(config(&lab))?;
    assert!(settings.starts_with(original), "{settings}");
    let files = [local.join("a.mkv"), local.join("Sub/b.mkv")];
    let here = || {
        let mut pairs = files.iter().zip(&bytes);
        pairs.all(|(path, bytes)| fs::read(path).is_ok_and(|found| found == *bytes))
    };
    wait("the files did not arrive", here);

    end(&daemon, "Movies")?;
    assert_eq!(pairs(&daemon)?, [""; 0]);
    assert_eq!(fs::read_to_string(config(&lab))?, original);
    let late = lab
        .cloud
        .library(|library| library.file(movies, "late.mkv", 9));
    thread::sleep(3 * EVERY);
    assert!(here() && !local.join("late.mkv").exists());
    let kept = lab.cloud.library(|library| library.tree(movies));
    assert_eq!(kept.len(), 4);

    let again = add(&daemon, id, &local)?;
    assert!(!again.create);
    assert_eq!(
        (again.present, again.download),
        (amount(2, 350), amount(1, 9))
    );
    apply(&daemon, &again.token)?;
    daemon.kill()?;
    let daemon = lab.headless(&lab.cloud.token())?;
    assert_eq!(pairs(&daemon)?, ["Movies"]);
    let late = lab.cloud.library(|library| library.bytes(late))?;
    wait("the late file did not arrive", || {
        fs::read(local.join("late.mkv")).is_ok_and(|found| found == late)
    });
    assert!(here());

    end(&daemon, "Movies")?;
    fs::remove_file(&files[1])?;
    let last = add(&daemon, id, &local)?;
    assert_eq!(last.skipped, [(Skipped::Deleted, 1)]);
    assert_eq!((last.present.files, last.download.files), (2, 0));
    apply(&daemon, &last.token)?;
    thread::sleep(3 * EVERY);
    assert!(!files[1].exists());
    assert_eq!(lab.cloud.take_unexpected(), [""; 0]);
    Ok(())
}

#[test]
fn the_totals_count_each_file_once_with_its_reason() -> io::Result<()> {
    let mut library = Library::new(24);
    let shows = library.folder(0, "Shows");
    library.file(shows, "new.mkv", 100);
    let same = library.file(shows, "same.mkv", 20);
    library.file(shows, "other.mkv", 30);
    for size in [40, 41] {
        library.file(shows, "twice.mkv", size);
    }
    library.file(shows, "case.mkv", 42);
    library.file(shows, "CASE.mkv", 43);
    for size in [44, 45] {
        let folder = library.folder(shows, "Double");
        library.file(folder, "x.mkv", size);
    }
    let hidden = library.file(shows, "hidden.mkv", 50);
    library.hide_checksum(hidden, true)?;
    let blocked = library.folder(shows, "Blocked");
    library.file(blocked, "inside.mkv", 60);
    library.file(shows, "Thumbs.db", 7);
    library.promise(shows, "huge.mkv", 1 << 60);
    let same = library.bytes(same)?;
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let local = lab.local("shows")?;
    fs::write(local.join("same.mkv"), same)?;
    fs::write(local.join("other.mkv"), "mine")?;
    fs::write(local.join("Blocked"), "mine")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let added = add(&daemon, shows, &local)?;
    assert_eq!(added.total.files, 13);
    assert_eq!(added.present, amount(1, 20));
    assert_eq!(added.download, amount(7, 310 + (1 << 60)));
    assert!(!added.fits);
    let skipped = [
        (Skipped::Conflict, 2),
        (Skipped::Name, 1),
        (Skipped::NoChecksum, 1),
        (Skipped::Excluded, 1),
    ];
    assert_eq!(added.skipped, skipped);

    lab.cloud.library(|library| {
        let huge = library.tree(shows)[Path::new("huge.mkv")];
        library.remove(huge)
    })?;
    apply(&daemon, &add(&daemon, shows, &local)?.token)?;
    let arrived = || -> io::Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        for folder in [local.clone(), local.join("Double")] {
            for entry in fs::read_dir(folder)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if entry.metadata()?.is_file() && !name.starts_with(".putio-sync") {
                    files.push(entry.path());
                }
            }
        }
        Ok(files)
    };
    // Three were here before, and the huge file is gone.
    let expected = 3 + added.download.files as usize - 1;
    let deadline = Instant::now() + Duration::from_secs(20);
    while arrived().map_or(0, |files| files.len()) < expected && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(3 * EVERY);
    let files = arrived()?;
    assert_eq!(files.len(), expected, "{files:?}");
    assert_eq!(fs::read(local.join("other.mkv"))?, b"mine");
    Ok(())
}

#[test]
fn a_folder_that_cannot_be_paired_is_refused_and_nothing_changes() -> io::Result<()> {
    let mut library = Library::new(25);
    let films = library.folder(0, "Films");
    let inner = library.folder(films, "Inner");
    let music = library.folder(0, "Music");
    let lab = Lab::new(DAEMON, library)?;
    let home = lab.local("home")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let films_here = home.join("films");
    apply(&daemon, &add(&daemon, films, &films_here)?.token)?;
    let before = fs::read_to_string(config(&lab))?;

    let file = home.join("file");
    fs::write(&file, "mine")?;
    let locked = home.join("locked");
    fs::create_dir(&locked)?;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500))?;
    let linked = home.join("linked");
    fs::create_dir(&linked)?;
    symlink(&file, linked.join("link"))?;
    let alias = home.join("alias");
    symlink(&films_here, &alias)?;
    let films_pair = || String::from("Films");
    let profile = lab.profile().canonicalize()?;
    for (remote, local, expected) in [
        (music, "music".into(), Refusal::Path),
        (
            music,
            file.clone(),
            Refusal::NotFolder { path: file.clone() },
        ),
        (
            music,
            locked.join("new"),
            Refusal::NotWritable {
                path: locked.join("new"),
            },
        ),
        (
            music,
            locked.clone(),
            Refusal::NotWritable {
                path: locked.clone(),
            },
        ),
        (music, profile.join("new/deep"), Refusal::Profile),
        (music, profile.clone(), Refusal::Profile),
        (
            music,
            home.join("films/new"),
            Refusal::LocalOverlap { pair: films_pair() },
        ),
        (
            music,
            alias.join("new"),
            Refusal::LocalOverlap { pair: films_pair() },
        ),
        (
            music,
            home.clone(),
            Refusal::LocalOverlap { pair: films_pair() },
        ),
        (
            inner,
            home.join("new"),
            Refusal::RemoteOverlap { pair: films_pair() },
        ),
        (
            films,
            home.join("new"),
            Refusal::RemoteOverlap { pair: films_pair() },
        ),
        (
            0,
            home.join("new"),
            Refusal::RemoteOverlap { pair: films_pair() },
        ),
    ] {
        assert_eq!(refused(&daemon, remote, &local)?, expected, "{local:?}");
    }
    let Refusal::Contents { reason } = refused(&daemon, music, &linked)? else {
        panic!("a link inside the folder is not refused")
    };
    assert!(reason.contains("\"link\""), "{reason}");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700))?;
    let gone = Refusal::NoPair {
        name: "films".into(),
    };
    assert_eq!(remove(&daemon, "films")?, Answer::Refused(gone));

    let away = home.join("away");
    fs::rename(&films_here, &away)?;
    let new = home.join("new");
    let Refusal::OtherPair { pair, .. } = refused(&daemon, music, &new)? else {
        panic!("a pair with a missing folder is not named")
    };
    assert_eq!(pair, "Films");
    assert_eq!(fs::read_to_string(config(&lab))?, before);
    assert!(!new.exists() && !lab.profile().join("preview.empty").exists());
    assert_eq!(pairs(&daemon)?, ["Films"]);

    end(&daemon, "Films")?;
    assert_eq!(pairs(&daemon)?, [""; 0]);
    apply(&daemon, &add(&daemon, music, &new)?.token)
}

#[test]
fn a_too_large_folder_is_refused_and_the_others_go_on() -> io::Result<()> {
    let mut library = Library::new(26);
    let films = library.folder(0, "Films");
    let wide = library.folder(0, "Wide");
    library.grow(wide, 100, 32_700);
    let flat = library.folder(0, "Flat");
    library.grow(flat, 0, 32_100);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let home = lab.local("home")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let here = home.join("films");
    apply(&daemon, &add(&daemon, films, &here)?.token)?;
    for large in [wide, flat] {
        let refusal = refused(&daemon, large, &home.join("large"))?;
        assert_eq!(refusal, Refusal::TooLarge);
    }
    let warning = daemon.call(Command::Snapshot)?.warning.unwrap_or_default();
    assert!(!warning.contains("limit"), "{warning}");
    lab.cloud.library(|library| library.file(films, "a.mkv", 5));
    wait("the other pair stopped", || here.join("a.mkv").exists());
    Ok(())
}

#[test]
fn a_preview_expires_when_anything_changes_and_no_pair_is_lost() -> io::Result<()> {
    let mut library = Library::new(27);
    let films = library.folder(0, "Films");
    let music = library.folder(0, "Music");
    let lab = Lab::new(DAEMON, library)?;
    let home = lab.local("home")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let (films_here, music_here) = (home.join("films"), home.join("music"));
    let expired = |token: &str| {
        let error = apply(&daemon, token).unwrap_err();
        assert_eq!(error.to_string(), EXPIRED);
    };

    let first = add(&daemon, films, &films_here)?;
    let second = add(&daemon, music, &music_here)?;
    apply(&daemon, &second.token)?;
    expired(&first.token);
    expired(&second.token);
    assert_eq!(pairs(&daemon)?, ["Music"]);

    let settings = fs::read_to_string(config(&lab))?;
    let token = add(&daemon, films, &films_here)?.token;
    fs::write(config(&lab), format!("{settings}# edited\n"))?;
    expired(&token);
    let token = add(&daemon, films, &films_here)?.token;
    lab.cloud
        .library(|library| library.file(films, "late.mkv", 5));
    expired(&token);
    let token = add(&daemon, films, &films_here)?.token;
    assert!(!films_here.exists());
    fs::create_dir(&films_here)?;
    expired(&token);

    let edited = settings.replace("mode = \"download\"", "mode = \"two-way\"");
    assert_ne!(edited, settings);
    fs::write(config(&lab), &edited)?;
    assert_eq!(
        refused(&daemon, films, &films_here)?,
        Refusal::SettingsChanged
    );
    assert_eq!(fs::read_to_string(config(&lab))?, edited);
    fs::write(config(&lab), settings)?;
    apply(&daemon, &add(&daemon, films, &films_here)?.token)?;
    assert_eq!(pairs(&daemon)?, ["Films", "Music"]);
    Ok(())
}

#[test]
fn a_kill_before_or_during_apply_leaves_all_or_nothing() -> io::Result<()> {
    let mut library = Library::new(28);
    let films = library.folder(0, "Films");
    let music = library.folder(0, "Music");
    let lab = Lab::new(DAEMON, library)?;
    let home = lab.local("home")?;
    let films_here = home.join("films");
    let mut daemon = lab.headless(&lab.cloud.token())?;
    let kept = add(&daemon, music, &home.join("music"))?;
    apply(&daemon, &kept.token)?;
    let without = fs::read_to_string(config(&lab))?;

    let token = add(&daemon, films, &films_here)?.token;
    daemon.kill()?;
    daemon = lab.headless(&lab.cloud.token())?;
    let error = apply(&daemon, &token).unwrap_err();
    assert_eq!(error.to_string(), EXPIRED);
    assert!(!films_here.exists());

    let (mut before, mut after) = (0, 0);
    for round in 0..25_u32 {
        let token = add(&daemon, films, &films_here)?.token;
        let profile = lab.profile();
        let call = thread::spawn(move || sync_client::call(&profile, Command::Apply { token }));
        let settings = || fs::read_to_string(config(&lab)).unwrap_or_default();
        let reached = || match round % 5 {
            0 => true,
            1 => films_here.exists(),
            2 => lab.profile().join("config.pending").exists(),
            3 => settings() != without,
            _ => false,
        };
        while !reached() && !call.is_finished() {
            thread::yield_now();
        }
        thread::sleep(Duration::from_micros(200) * (round / 5));
        daemon.kill()?;
        let _ = call.join();
        daemon = lab.headless(&lab.cloud.token())?;
        let settings = fs::read_to_string(config(&lab))?;
        match pairs(&daemon)?.as_slice() {
            [music] if music == "Music" => {
                assert_eq!(settings, without);
                before += 1;
            }
            [films, music] if (films.as_str(), music.as_str()) == ("Films", "Music") => {
                assert!(settings.starts_with(&without) && films_here.exists());
                end(&daemon, "Films")?;
                assert_eq!(fs::read_to_string(config(&lab))?, without);
                after += 1;
            }
            other => panic!(
                "{other:?} after round {round}: {settings}\n{:?}",
                daemon.call(Command::Snapshot)
            ),
        }
        if films_here.exists() {
            fs::remove_dir_all(&films_here)?;
        }
    }
    println!("{before} kills before the change, {after} after it");
    assert!(before > 0 && after > 0, "{before} before, {after} after");
    Ok(())
}

#[test]
fn the_whole_account_can_be_one_pair() -> io::Result<()> {
    let mut library = Library::new(29);
    let films = library.folder(0, "Films");
    library.file(films, "a.mkv", 5);
    library.file(0, "b.mkv", 6);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let home = lab.local("home")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let local = home.join("all");
    let added = add(&daemon, 0, &local)?;
    assert_eq!((added.name.as_str(), added.total), ("putio", amount(2, 11)));
    apply(&daemon, &added.token)?;
    wait("the files did not arrive", || {
        local.join("Films/a.mkv").exists() && local.join("b.mkv").exists()
    });
    let refusal = refused(&daemon, films, &home.join("films"))?;
    let pair = String::from("putio");
    assert_eq!(refusal, Refusal::RemoteOverlap { pair });
    Ok(())
}

#[test]
fn a_folder_can_be_removed_while_a_file_arrives() -> io::Result<()> {
    let mut library = Library::new(30);
    let films = library.folder(0, "Films");
    let big = library.file(films, "big.mkv", 4 << 20);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((1, EVERY));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    apply(&daemon, &add(&daemon, films, &local)?.token)?;
    lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(20),
    });
    let running = || -> io::Result<bool> {
        let folders = daemon.call(Command::Snapshot)?.folders;
        let pairs = folders.map(|folders| folders.pairs).unwrap_or_default();
        let mut downloads = pairs.iter().filter_map(|pair| pair.downloads);
        Ok(downloads.any(|downloads| downloads.received > 0))
    };
    wait("no download started", || running().is_ok_and(|on| on));
    end(&daemon, "Films")?;
    lab.cloud.set_link(Link::default());
    lab.cloud.take_requests();
    thread::sleep(3 * EVERY);
    let requests = lab.cloud.take_requests();
    assert!(!requests.iter().any(|line| line.contains("download")));
    assert!(!local.join("big.mkv").exists());
    let bytes = lab.cloud.library(|library| library.bytes(big))?;
    apply(&daemon, &add(&daemon, films, &local)?.token)?;
    wait("the file did not arrive", || {
        fs::read(local.join("big.mkv")).is_ok_and(|found| found == bytes)
    });
    Ok(())
}
