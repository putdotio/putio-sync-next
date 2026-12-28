#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, io, thread};
use sync_client::{Action, Addition, Amount, Answer, Command, Refusal, Removal, Skipped};
use sync_lab::{ACCOUNT, Daemon, Lab, Library, Link};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const EVERY: Duration = Duration::from_millis(400);
const EXPIRED: &str =
    "Preview expired. Something changed after it, so nothing was applied. Run the command again.";

fn answer(daemon: &Daemon, command: Command) -> io::Result<Answer> {
    let answer = daemon.call(command)?.answer;
    answer.ok_or_else(|| io::Error::other("The daemon gave no answer."))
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
    let (account, name) = (Some(ACCOUNT), name.into());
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

    let id = movies;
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
    let refusal = refused(&daemon, music, &linked)?;
    let path = "link".into();
    assert_eq!(refusal, Refusal::Link { path });
    assert!(!refusal.to_string().contains("xclude"), "{refusal}");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700))?;
    let gone = Refusal::NoPair {
        name: "films".into(),
        known: vec!["Films".into()],
    };
    assert_eq!(remove(&daemon, "films")?, Answer::Refused(gone));

    let away = home.join("away");
    fs::rename(&films_here, &away)?;
    let new = home.join("new");
    add(&daemon, music, &new)?;
    let same = refused(&daemon, music, &films_here)?;
    assert!(matches!(same, Refusal::Contents { .. }), "{same:?}");
    for local in [
        films_here.join("new"),
        home.clone(),
        away.clone(),
        away.join("new"),
    ] {
        let expected = Refusal::LocalOverlap { pair: films_pair() };
        assert_eq!(refused(&daemon, music, &local)?, expected, "{local:?}");
    }
    let expected = Refusal::NotFolder {
        path: alias.clone(),
    };
    assert_eq!(refused(&daemon, music, &alias.join("new"))?, expected);
    let expected = Refusal::RemoteOverlap { pair: films_pair() };
    assert_eq!(refused(&daemon, inner, &new)?, expected);
    assert_eq!(fs::read_to_string(config(&lab))?, before);
    assert!(!new.exists() && !lab.profile().join("preview.empty").exists());
    assert_eq!(pairs(&daemon)?, ["Films"]);

    end(&daemon, "Films")?;
    assert_eq!(pairs(&daemon)?, [""; 0]);
    fs::rename(&away, &films_here)?;
    fs::remove_dir_all(&linked)?;
    fs::remove_file(&alias)?;
    let refusal = refused(&daemon, music, &home)?;
    let path = "films".into();
    assert_eq!(refusal, Refusal::Nested { path });
    assert!(refusal.to_string().contains("films/.putio-sync-root"));
    fs::remove_file(films_here.join(".putio-sync-root"))?;
    apply(&daemon, &add(&daemon, music, &home)?.token)
}

/// What `apply` would do with this text in the settings file.
fn edit(daemon: &Daemon, lab: &Lab, text: &str) -> io::Result<Answer> {
    fs::write(config(lab), text)?;
    answer(daemon, Command::Review)
}

fn accept(daemon: &Daemon, lab: &Lab, text: &str) -> io::Result<()> {
    match edit(daemon, lab, text)? {
        Answer::Review(seen) => apply(daemon, &seen.token),
        other => Err(io::Error::other(format!("{other:?}"))),
    }
}

fn section(name: &str, local: &Path, remote: u64) -> String {
    format!(
        "\n[folders.{ACCOUNT}.pairs.{name}]\nlocal = {local:?}\nremote = {remote}\nmode = 'download'\n"
    )
}

#[test]
fn another_accounts_wait_is_private() -> io::Result<()> {
    let mut library = Library::new(51);
    let [films, music, docs] = ["Archive", "Secret", "Docs"].map(|name| library.folder(0, name));
    let lab = Lab::new(DAEMON, library)?;
    let home = lab.local("home")?;
    let (drive, away) = (home.join("Gig"), home.join("away"));
    let first = drive.join("private-films");
    let later = home.join("private-music");
    let second = drive.join("docs");
    let daemon = lab.headless(&lab.cloud.token())?;
    apply(&daemon, &add(&daemon, films, &first)?.token)?;
    apply(&daemon, &add(&daemon, music, &later)?.token)?;
    daemon.call(Command::Logout)?;
    daemon.kill()?;
    fs::rename(&drive, &away)?;
    fs::create_dir(&drive)?;
    lab.cloud.set_account(ACCOUNT + 1);
    let daemon = lab.headless(&lab.cloud.token())?;
    let ask = || {
        daemon.call(Command::Add {
            account: ACCOUNT + 1,
            remote: docs,
            local: second.clone(),
        })
    };
    let held = |path: &Path, after| -> io::Result<()> {
        lab.hold(path, after)?;
        let reply = ask();
        lab.release()?;
        let reply = reply?;
        let text = serde_json::to_string(&reply)?;
        assert!(
            !text.contains("private-") && !text.contains("Secret") && !text.contains("Archive"),
            "{text}"
        );
        assert!(
            matches!(reply.answer, Some(Answer::Refused(Refusal::Waiting { .. }))),
            "{text}"
        );
        assert!(!second.try_exists()?);
        Ok(())
    };
    held(&later, 0)?;
    wait(
        "the changed parent was not reported",
        || matches!(ask(), Ok(reply) if matches!(reply.answer, Some(Answer::Refused(Refusal::Contents { .. })))),
    );
    fs::rename(away.join("private-films"), &first)?;
    held(&first, 1)?;
    wait(
        "the released folder did not open",
        || matches!(ask(), Ok(reply) if matches!(reply.answer, Some(Answer::Add(_)))),
    );
    Ok(())
}

#[test]
fn a_pair_moved_under_a_replaced_parent_still_needs_its_marker() -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let mut library = Library::new(51);
    let [films, docs] = ["Films", "Docs"].map(|name| library.folder(0, name));
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let home = lab.local("home")?;
    let (drive, away) = (home.join("Gig"), home.join("away"));
    let first = drive.join("films");
    let marker = first.join(".putio-sync-root");
    let second = drive.join("docs");
    let daemon = lab.headless(&lab.cloud.token())?;
    apply(&daemon, &add(&daemon, films, &first)?.token)?;
    daemon.kill()?;
    let inode = fs::metadata(&first)?.ino();
    let saved = fs::read(&marker)?;
    fs::rename(&drive, &away)?;
    fs::create_dir(&drive)?;
    fs::rename(away.join("films"), &first)?;
    assert_eq!(fs::metadata(&first)?.ino(), inode);
    assert_eq!(fs::read(&marker)?, saved);
    let daemon = lab.headless(&lab.cloud.token())?;
    lab.cloud
        .library(|library| library.file(films, "late.mkv", 300));
    wait("late.mkv", || first.join("late.mkv").exists());
    let token = add(&daemon, docs, &second)?.token;
    fs::remove_file(&marker)?;
    let folders = daemon.call(Command::Folders)?.folders.expect("the folders");
    assert!(folders.pairs[0].unavailable.is_some());
    assert!(apply(&daemon, &token).is_err());
    assert!(matches!(
        refused(&daemon, docs, &second)?,
        Refusal::OtherPair { .. }
    ));
    assert!(!second.try_exists()?);
    Ok(())
}

#[test]
fn add_waits_for_a_replaced_parent() -> io::Result<()> {
    replaced_parent(false)
}

#[test]
fn apply_waits_for_a_replaced_parent() -> io::Result<()> {
    replaced_parent(true)
}

fn replaced_parent(preview_first: bool) -> io::Result<()> {
    let mut library = Library::new(51);
    let [films, docs, music] = ["Films", "Docs", "Music"].map(|name| library.folder(0, name));
    library.file(docs, "new.txt", 300);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let home = lab.local("home")?;
    let (drive, away) = (home.join("Gig"), home.join("away"));
    let first = drive.join("media/films");
    let second = drive.join("docs");
    let daemon = lab.headless(&lab.cloud.token())?;
    apply(&daemon, &add(&daemon, films, &first)?.token)?;
    let before = fs::read(config(&lab))?;
    let preview = add(&daemon, docs, &second)?;
    fs::rename(&drive, &away)?;
    if !preview_first {
        let reason = refused(&daemon, docs, &second)?;
        assert!(matches!(reason, Refusal::OtherPair { .. }));
        assert!(!drive.try_exists()?);
    }
    fs::create_dir(&drive)?;
    let daemon = if preview_first {
        let message = apply(&daemon, &preview.token).unwrap_err().to_string();
        assert!(
            message.contains("Films") && message.contains("parent folder"),
            "{message}"
        );
        daemon
    } else {
        daemon.kill()?;
        let daemon = lab.headless(&lab.cloud.token())?;
        let reason = refused(&daemon, docs, &second)?;
        assert!(matches!(&reason, Refusal::OtherPair { pair, .. } if pair == "Films"));
        assert!(reason.to_string().contains("parent folder"));
        daemon
    };
    assert_eq!(fs::read(config(&lab))?, before);
    assert_eq!(fs::read_dir(&drive)?.count(), 0);
    if preview_first {
        fs::rename(&away, &drive)?;
    } else {
        apply(&daemon, &add(&daemon, music, &home.join("music"))?.token)?;
        fs::create_dir(&second)?;
        let reason = refused(&daemon, docs, &second)?;
        assert!(matches!(reason, Refusal::OtherPair { .. }));
        assert_eq!(fs::read_dir(&second)?.count(), 0);
        end(&daemon, "Films")?;
    }
    apply(&daemon, &add(&daemon, docs, &second)?.token)?;
    wait("new.txt", || second.join("new.txt").exists());
    Ok(())
}

#[test]
fn a_missing_drive_stops_only_its_own_pair() -> io::Result<()> {
    let mut library = Library::new(51);
    let [films, docs, music, shows] =
        ["Films", "Docs", "Music", "Shows"].map(|name| library.folder(0, name));
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let home = lab.local("home")?;
    let media = lab.local("media")?;
    let (drive, away) = (media.join("Gig"), home.join("away"));
    let daemon = lab.headless(&lab.cloud.token())?;
    let arrives = |remote, name: &str, local: &Path| {
        lab.cloud.library(|library| library.file(remote, name, 300));
        wait(name, || local.join(name).exists());
    };
    let films_here = drive.join("films");
    accept(
        &daemon,
        &lab,
        &section("films", &films_here, films).replacen('\n', "download_limit_kib = 1048576\n", 1),
    )?;
    arrives(films, "1.mkv", &films_here);
    thread::sleep(EVERY);
    let alone = fs::read_to_string(config(&lab))?;

    fs::rename(&drive, &away)?;
    let docs_here = home.join("docs");
    apply(&daemon, &add(&daemon, docs, &docs_here)?.token)?;
    arrives(docs, "2.mkv", &docs_here);
    let text = fs::read_to_string(config(&lab))?;
    let more = text.clone() + &section("music", &home.join("music"), music);
    accept(&daemon, &lab, &more)?;
    arrives(music, "3.mkv", &home.join("music"));

    // A change of the missing pair needs its folder, and only that pair is named.
    let local = format!("{films_here:?}");
    let own = more.replacen(
        &format!("remote = {films}"),
        &format!("remote = {shows}"),
        1,
    );
    let mode = more.replacen("'download'", "'two-way'", 1);
    assert!(own != more && mode != more && more.contains(&local));
    for changed in [own, mode] {
        let seen = edit(&daemon, &lab, &changed)?;
        let Answer::Refused(Refusal::Pair { name, .. }) = &seen else {
            panic!("{seen:?}");
        };
        assert_eq!(name, "films");
    }
    for inside in [films_here.join("a"), drive.clone(), away.join("films/a")] {
        let seen = edit(
            &daemon,
            &lab,
            &(more.clone() + &section("shows", &inside, shows)),
        )?;
        let Answer::Refused(Refusal::Pair { name, reason }) = seen else {
            panic!("{inside:?}: {seen:?}");
        };
        assert_eq!(name, "shows");
        let pair = "films".into();
        assert_eq!(*reason, Refusal::LocalOverlap { pair }, "{inside:?}");
    }

    // An edit waits, so remove leaves the file alone. After apply it works.
    let edited = more.clone() + &section("shows", &home.join("shows"), shows);
    fs::write(config(&lab), &edited)?;
    let error = remove(&daemon, "films").unwrap_err().to_string();
    assert!(
        error.starts_with("config.toml has folder changes."),
        "{error}"
    );
    assert_eq!(fs::read_to_string(config(&lab))?, edited);
    accept(&daemon, &lab, &edited)?;
    assert!(!drive.exists(), "something wrote to the place of the drive");
    assert!(matches!(remove(&daemon, "films")?, Answer::Remove(_)));

    fs::rename(&away, &drive)?;
    arrives(films, "4.mkv", &films_here);
    arrives(docs, "5.mkv", &docs_here);
    fs::rename(&drive, &away)?;
    // Its place is free once the pair goes away.
    let own = alone.split_once('\n').map_or("", |(_, rest)| rest);
    let without = edited.replacen(own, "", 1);
    assert_ne!(without, edited);
    accept(&daemon, &lab, &(without + &section("other", &drive, films)))?;
    arrives(films, "6.mkv", &drive);
    assert_eq!(pairs(&daemon)?, ["Docs", "music", "other", "shows"]);
    assert_eq!(
        fs::read_dir(away.join("films"))?
            .flatten()
            .filter(|file| file.path().extension().is_some())
            .count(),
        2
    );
    Ok(())
}

#[test]
fn a_folder_that_sync_cannot_open_is_not_missing() -> io::Result<()> {
    let mut library = Library::new(52);
    let films = library.folder(0, "Films");
    let music = library.folder(0, "Music");
    let lab = Lab::new(DAEMON, library)?;
    let home = lab.local("home")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let (media, away) = (home.join("media"), home.join("away"));
    let here = media.join("films");
    apply(&daemon, &add(&daemon, films, &here)?.token)?;
    let check = |case: &str| -> io::Result<()> {
        let seen = refused(&daemon, music, &home.join("music"))?;
        let Refusal::OtherPair { pair, .. } = &seen else {
            panic!("{case}: {seen:?}");
        };
        assert_eq!(pair, "Films", "{case}");
        Ok(())
    };
    fs::set_permissions(&media, fs::Permissions::from_mode(0o000))?;
    let closed = check("no permission");
    fs::set_permissions(&media, fs::Permissions::from_mode(0o700))?;
    closed?;
    fs::rename(&here, &away)?;
    symlink(&away, &here)?;
    check("a link")?;
    fs::remove_file(&here)?;
    fs::create_dir(&here)?;
    check("another folder on the same drive")?;
    fs::remove_dir(&here)?;
    add(&daemon, music, &home.join("music")).map(drop)
}

/// Another folder can never take over what Sync knows, wherever the drive appears.
#[test]
fn two_pairs_never_work_in_one_folder_after_the_drive_comes_back_elsewhere() -> io::Result<()> {
    let mut library = Library::new(53);
    let [films, docs, shows] = ["Films", "Docs", "Shows"].map(|name| library.folder(0, name));
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let home = lab.local("home")?;
    let (gig, away, docs_here) = (home.join("media/Gig"), home.join("away"), home.join("docs"));
    let daemon = lab.headless(&lab.cloud.token())?;
    apply(&daemon, &add(&daemon, films, &gig.join("films"))?.token)?;
    fs::rename(&gig, &away)?;
    apply(&daemon, &add(&daemon, docs, &docs_here)?.token)?;
    let file = |remote, name: &str| lab.cloud.library(|library| library.file(remote, name, 300));

    // At another path only the new pair works, and no pair can start in the old folder there.
    file(films, "1.mkv");
    file(docs, "2.mkv");
    wait("2.mkv", || docs_here.join("2.mkv").exists());
    for local in [away.clone(), away.join("films"), away.join("films/new")] {
        let expected = Refusal::LocalOverlap {
            pair: "Films".into(),
        };
        assert_eq!(refused(&daemon, shows, &local)?, expected, "{local:?}");
    }

    // At the path of the new pair, neither of them works.
    let held = home.join("held");
    fs::rename(&docs_here, &held)?;
    fs::rename(away.join("films"), &docs_here)?;
    file(docs, "3.mkv");
    thread::sleep(EVERY * 5);
    for name in ["1.mkv", "2.mkv", "3.mkv"] {
        assert!(!docs_here.join(name).exists(), "{name}");
    }
    let folders = daemon.call(Command::Folders)?.folders.expect("the folders");
    assert!(folders.pairs.iter().all(|pair| pair.unavailable.is_some()));

    fs::create_dir_all(&gig)?;
    fs::rename(&docs_here, gig.join("films"))?;
    fs::rename(&held, &docs_here)?;
    wait("1.mkv", || gig.join("films/1.mkv").exists());
    wait("3.mkv", || docs_here.join("3.mkv").exists());
    assert!(!docs_here.join("1.mkv").exists() && !gig.join("films/3.mkv").exists());
    Ok(())
}

#[test]
fn a_too_large_folder_is_refused_and_the_others_go_on() -> io::Result<()> {
    let mut library = Library::new(26);
    let films = library.folder(0, "Films");
    let wide = library.folder(0, "Wide");
    library.grow(wide, 100, 32_669);
    let flat = library.folder(0, "Flat");
    library.grow(flat, 0, 32_768);
    let nested = library.folder(0, "Nested");
    library.grow(nested, 4_097, 0);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let home = lab.local("home")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let here = home.join("films");
    apply(&daemon, &add(&daemon, films, &here)?.token)?;
    let full = add(&daemon, flat, &home.join("flat"))?;
    assert_eq!(full.total.files, 32_768);
    for (large, text) in [
        (wide, "The put.io folder /Wide has more than 32,768 items."),
        (
            nested,
            "The put.io folder /Nested has more than 4,096 folders.",
        ),
    ] {
        let refusal = refused(&daemon, large, &home.join("large"))?;
        let help = "Choose a smaller one, or move items out of it on put.io.";
        assert_eq!(refusal.to_string(), format!("{text} {help}"));
    }
    let warning = daemon.call(Command::Snapshot)?.warning.unwrap_or_default();
    assert!(!warning.contains("more than"), "{warning}");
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
    let error = ask(&daemon, films, &films_here).unwrap_err().to_string();
    assert!(
        error.starts_with("config.toml has folder changes."),
        "{error}"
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

fn copy(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir(to)?;
    fs::set_permissions(to, from.metadata()?.permissions())?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let to = to.join(entry.file_name());
        if entry.metadata()?.is_dir() {
            copy(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

#[test]
fn a_copy_of_a_known_folder_is_another_folder() -> io::Result<()> {
    let mut library = Library::new(36);
    let movies = library.folder(0, "Movies");
    library.file(movies, "a.mkv", 30);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let local = lab.local("movies")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, movies)?;
    wait("the file did not arrive", || local.join("a.mkv").exists());
    thread::sleep(EVERY);
    end(&daemon, "films")?;
    let other = local.with_file_name("copy");
    copy(&local, &other)?;
    assert_eq!(add(&daemon, movies, &other)?.name, "Movies");
    assert_eq!(add(&daemon, movies, &local)?.name, "films");
    Ok(())
}

/// The private folders of Sync on the drive of a paired folder.
#[cfg(target_os = "linux")]
fn private(local: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = fs::read_dir(local)?.map(|entry| entry.map(|entry| entry.path()));
    let entries = entries.collect::<io::Result<Vec<_>>>()?;
    let private = |path: &PathBuf| path.to_string_lossy().contains(".putio-sync-stage-");
    Ok(entries.into_iter().filter(private).collect())
}

#[cfg(target_os = "linux")]
#[test]
fn a_folder_on_another_drive_downloads_again_after_remove_and_add() -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    for killed in [false, true] {
        let mut library = Library::new(31);
        let films = library.folder(0, "Films");
        library.file(films, "a.mkv", 300);
        let mut lab = Lab::new(DAEMON, library)?;
        lab.downloads = Some((1, EVERY));
        let drive = tempfile::tempdir_in("/dev/shm")?;
        assert_ne!(
            drive.path().metadata()?.dev(),
            lab.profile().metadata()?.dev()
        );
        let local = drive.path().canonicalize()?.join("films");
        fs::create_dir(&local)?;
        let mut daemon = lab.headless(&lab.cloud.token())?;
        apply(&daemon, &add(&daemon, films, &local)?.token)?;
        wait("the first file did not arrive", || {
            local.join("a.mkv").exists()
        });
        lab.cloud.set_link(Link {
            delay: Duration::ZERO,
            pace: Duration::from_millis(20),
        });
        let big = lab
            .cloud
            .library(|library| library.file(films, "big.mkv", 4 << 20));
        let partial = || {
            let stages = private(&local).unwrap_or_default();
            let files = stages.iter().filter_map(|stage| fs::read_dir(stage).ok());
            let mut files = files.flatten().flatten();
            files.any(|file| file.metadata().is_ok_and(|file| file.len() > 10_000))
        };
        wait("no download started", partial);
        end(&daemon, "Films")?;
        if killed {
            daemon.kill()?;
            daemon = lab.headless(&lab.cloud.token())?;
        }
        wait("the partial file stayed", || {
            private(&local).is_ok_and(|private| private.is_empty())
        });
        assert!(local.join("a.mkv").exists() && !local.join("big.mkv").exists());
        lab.cloud.set_link(Link::default());
        apply(&daemon, &add(&daemon, films, &local)?.token)?;
        let bytes = lab.cloud.library(|library| library.bytes(big))?;
        wait("no download after remove and add", || {
            fs::read(local.join("big.mkv")).is_ok_and(|found| found == bytes)
        });

        let copied = local.with_file_name("copy");
        copy(&local, &copied)?;
        fs::remove_file(copied.join("big.mkv"))?;
        end(&daemon, "Films")?;
        let refusal = refused(&daemon, films, &copied)?;
        let [stage] = &private(&copied)?[..] else {
            panic!("no private folder in the copy")
        };
        let path = PathBuf::from(stage.file_name().expect("a name"));
        assert_eq!(refusal, Refusal::Copied { path });
        fs::rename(stage, drive.path().join("moved"))?;
        apply(&daemon, &add(&daemon, films, &copied)?.token)?;
        wait("no download into the copy", || {
            fs::read(copied.join("big.mkv")).is_ok_and(|found| found == bytes)
        });
    }
    Ok(())
}

/// Save this pair in the settings file, and ask what `apply` would do.
fn review(daemon: &Daemon, lab: &Lab, pair: (&str, &Path, u64, &str)) -> io::Result<Answer> {
    let (name, local, remote, mode) = pair;
    let text = format!(
        "download_limit_kib = 1048576\n[folders.{ACCOUNT}.pairs.{name}]\nlocal = {local:?}\nremote = {remote}\nmode = '{mode}'\n"
    );
    fs::write(config(lab), text)?;
    answer(daemon, Command::Review)
}

#[test]
fn a_file_can_take_the_name_of_a_folder_that_moved_away() -> io::Result<()> {
    let mut library = Library::new(227);
    let films = library.folder(0, "Films");
    let show = library.folder(films, "Show");
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    let daemon = lab.headless(&lab.cloud.token())?;
    let local = lab.local("films")?;
    let paired = daemon.pair("show", &lab.local("show")?, show)?;
    daemon.call(Command::Pause {
        account: ACCOUNT,
        revision: paired.revision,
        name: "show".into(),
        paused: true,
    })?;
    lab.cloud.library(|library| library.move_to(show, 0))?;
    let file = lab
        .cloud
        .library(|library| library.file(films, "Show", 300));
    lab.cloud
        .refuse_folder(show, Some((503, "ServiceUnavailable")));
    let seen = review(&daemon, &lab, ("films", &local, films, "download"))?;
    let Answer::Review(seen) = seen else {
        panic!("{seen:?}");
    };
    assert_eq!(seen.removed[0].remote_path, Some("/Films/Show".into()));
    apply(&daemon, &seen.token)?;
    let bytes = lab.cloud.library(|library| library.bytes(file))?;
    let wrong = local.join(format!("Show-{file}"));
    wait("the replacement file", || {
        local.join("Show").is_file() || wrong.is_file()
    });
    assert!(!wrong.exists(), "downloaded to {wrong:?}");
    assert_eq!(fs::read(local.join("Show"))?, bytes);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_pair_on_another_drive_can_change_and_a_copy_of_it_is_refused() -> io::Result<()> {
    let mut library = Library::new(41);
    let films = library.folder(0, "Films");
    let shows = library.folder(0, "Shows");
    library.file(films, "a.mkv", 300);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((1, EVERY));
    let drive = tempfile::tempdir_in("/dev/shm")?;
    let drive = drive.path().canonicalize()?;
    let (local, moved) = (drive.join("films"), drive.join("moved"));
    fs::create_dir(&local)?;
    let daemon = lab.headless(&lab.cloud.token())?;
    apply(&daemon, &add(&daemon, films, &local)?.token)?;
    wait("the first file", || local.join("a.mkv").exists());
    assert_eq!(private(&local)?.len(), 1);
    for (round, (name, place, remote, mode)) in [
        ("cinema", &local, films, "download"),
        ("cinema", &moved, films, "download"),
        ("cinema", &moved, shows, "download"),
        ("cinema", &moved, shows, "two-way"),
    ]
    .into_iter()
    .enumerate()
    {
        if round == 1 {
            fs::rename(&local, &moved)?;
            // The old path has another folder now, which is not a missing one.
            fs::create_dir(&local)?;
        }
        let seen = review(&daemon, &lab, (name, place, remote, mode))?;
        let Answer::Review(seen) = seen else {
            panic!("{round}: {seen:?}");
        };
        apply(&daemon, &seen.token)?;
        if mode == "download" {
            let file = format!("{round}.mkv");
            lab.cloud
                .library(|library| library.file(remote, &file, 300));
            wait(&file, || place.join(&file).exists());
        }
        assert_eq!(private(place)?.len(), 1, "{round}");
    }
    let copied = drive.join("copy");
    copy(&moved, &copied)?;
    let seen = review(&daemon, &lab, ("cinema", &copied, shows, "download"))?;
    let Answer::Refused(Refusal::Pair { name, reason }) = &seen else {
        panic!("{seen:?}");
    };
    assert_eq!(name, "cinema");
    assert!(matches!(**reason, Refusal::Copied { .. }), "{seen:?}");
    Ok(())
}

#[test]
fn a_deleted_file_stays_deleted_when_the_folder_would_get_another_name() -> io::Result<()> {
    let mut wrong = Vec::new();
    for case in ["by hand", "renamed", "numbered"] {
        let mut library = Library::new(32);
        let other = library.folder(0, "Other");
        let twin = library.folder(other, "Movies");
        let movies = library.folder(0, "Movies");
        library.file(movies, "a.mkv", 30);
        library.file(movies, "b.mkv", 40);
        let mut lab = Lab::new(DAEMON, library)?;
        lab.downloads = Some((2, EVERY));
        let (local, twin_local) = (lab.local("movies")?, lab.local("twin")?);
        let daemon = lab.headless(&lab.cloud.token())?;
        let first = match case {
            "by hand" => {
                daemon.pair("films", &local, movies)?;
                "films"
            }
            "numbered" => {
                apply(&daemon, &add(&daemon, twin, &twin_local)?.token)?;
                apply(&daemon, &add(&daemon, movies, &local)?.token)?;
                "Movies-2"
            }
            _ => {
                apply(&daemon, &add(&daemon, movies, &local)?.token)?;
                "Movies"
            }
        };
        wait("the files did not arrive", || {
            local.join("a.mkv").exists() && local.join("b.mkv").exists()
        });
        thread::sleep(EVERY);
        end(&daemon, first)?;
        fs::remove_file(local.join("b.mkv"))?;
        match case {
            "renamed" => lab
                .cloud
                .library(|library| library.rename(movies, "Cinema"))?,
            "numbered" => end(&daemon, "Movies")?,
            _ => (),
        }
        let again = add(&daemon, movies, &local)?;
        apply(&daemon, &again.token)?;
        thread::sleep(3 * EVERY);
        if local.join("b.mkv").exists() || again.skipped != [(Skipped::Deleted, 1)] {
            wrong.push(format!("{case}: {} {:?}", again.name, again.skipped));
        } else {
            assert_eq!(again.name, first, "{case}");
        }
    }
    assert!(wrong.is_empty(), "deleted files came back: {wrong:?}");
    Ok(())
}

#[test]
fn a_folder_can_be_removed_without_put_io() -> io::Result<()> {
    let mut library = Library::new(33);
    let folders = ["Films", "Music", "Shows"].map(|name| library.folder(0, name));
    let lab = Lab::new(DAEMON, library)?;
    let home = lab.local("home")?;
    let mut daemon = lab.headless(&lab.cloud.token())?;
    for (id, name) in folders.into_iter().zip(["films", "music", "shows"]) {
        apply(&daemon, &add(&daemon, id, &home.join(name))?.token)?;
    }
    lab.cloud.take_requests();
    end(&daemon, "Shows")?;
    assert_eq!(lab.cloud.take_requests(), [""; 0]);
    let settings = || fs::read_to_string(config(&lab));
    let has = |name: &str| settings().is_ok_and(|text| text.contains(&format!("pairs.{name}]")));
    assert!(has("Films") && has("Music") && !has("Shows"));

    lab.cloud.set_offline(true);
    end(&daemon, "Music")?;
    assert!(has("Films") && !has("Music"));
    daemon.kill()?;
    daemon = lab.headless(&lab.cloud.token())?;
    assert_eq!(daemon.call(Command::Snapshot)?.account, None);
    fs::rename(home.join("films"), home.join("away"))?;
    for seen in [false, true] {
        let (account, name) = (None, "Films".into());
        let Answer::Remove(removal) = answer(&daemon, Command::Remove { account, name })? else {
            panic!("not removed")
        };
        fs::write(config(&lab), settings()? + "# edited\n")?;
        if seen {
            daemon.call(Command::Snapshot)?;
        }
        let error = apply(&daemon, &removal.token).unwrap_err();
        assert_eq!(error.to_string(), EXPIRED, "{seen}");
    }
    let (account, name) = (None, "Films".into());
    let Answer::Remove(removal) = answer(&daemon, Command::Remove { account, name })? else {
        panic!("not removed")
    };
    apply(&daemon, &removal.token)?;
    assert!(!has("Films"));
    lab.cloud.set_offline(false);
    Ok(())
}

#[test]
fn a_known_folder_is_refused_while_another_pair_has_its_name() -> io::Result<()> {
    let mut library = Library::new(34);
    let films = library.folder(0, "Films");
    let file = library.file(films, "a.mkv", 30);
    let more = library.folder(0, "More");
    let twin = library.folder(more, "Films");
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let (local, other) = (lab.local("films")?, lab.local("other")?);
    let daemon = lab.headless(&lab.cloud.token())?;
    apply(&daemon, &add(&daemon, films, &local)?.token)?;
    wait("the file did not arrive", || local.join("a.mkv").exists());
    thread::sleep(EVERY);
    end(&daemon, "Films")?;
    fs::remove_file(local.join("a.mkv"))?;
    let added = add(&daemon, twin, &other)?;
    assert_eq!(added.name, "Films-2");

    daemon.pair("Films", &other, twin)?;
    let before = fs::read_to_string(config(&lab))?;
    let pair = String::from("Films");
    assert_eq!(
        refused(&daemon, films, &local)?,
        Refusal::NameTaken { pair }
    );
    assert_eq!(fs::read_to_string(config(&lab))?, before);
    end(&daemon, "Films")?;
    let again = add(&daemon, films, &local)?;
    assert_eq!(again.skipped, [(Skipped::Deleted, 1)]);
    apply(&daemon, &again.token)?;
    thread::sleep(3 * EVERY);
    assert!(!local.join("a.mkv").exists());
    assert!(lab.cloud.library(|library| library.bytes(file)).is_ok());
    Ok(())
}

#[test]
fn the_first_download_check_uses_the_listing_of_apply() -> io::Result<()> {
    let mut library = Library::new(35);
    let films = library.folder(0, "Films");
    let inner = library.folder(films, "Inner");
    library.file(inner, "a.mkv", 30);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, Duration::from_secs(60)));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let token = add(&daemon, films, &local)?.token;
    lab.cloud.take_requests();
    apply(&daemon, &token)?;
    wait("the file did not arrive", || {
        local.join("Inner/a.mkv").exists()
    });
    let requests = lab.cloud.take_requests();
    let list = format!("GET /v2/files/list?parent_id={inner}&");
    let listed = requests.iter().filter(|line| line.starts_with(&list));
    assert_eq!(listed.count(), 1, "{requests:?}");
    Ok(())
}

#[test]
fn a_file_that_put_io_renamed_meanwhile_counts_as_here() -> io::Result<()> {
    let mut library = Library::new(37);
    let films = library.folder(0, "Films");
    let file = library.file(films, "old.mkv", 40);
    library.file(films, "same.mkv", 50);
    let one = library.file(films, "one.mkv", 60);
    let two = library.file(films, "two.mkv", 70);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    apply(&daemon, &add(&daemon, films, &local)?.token)?;
    wait("the files did not arrive", || {
        ["old.mkv", "same.mkv", "one.mkv", "two.mkv"]
            .iter()
            .all(|name| local.join(name).exists())
    });
    thread::sleep(EVERY);
    end(&daemon, "Films")?;
    lab.cloud.library(|library| {
        library.rename(file, "new.mkv")?;
        // Sync does not follow files that trade their names, but both are here.
        library.rename(one, "between.mkv")?;
        library.rename(two, "one.mkv")?;
        library.rename(one, "two.mkv")
    })?;
    let added = add(&daemon, films, &local)?;
    assert_eq!(
        (added.present, added.download),
        (amount(4, 220), amount(0, 0))
    );
    assert_eq!(added.skipped, []);
    apply(&daemon, &added.token)?;
    wait("the file did not get its new name", || {
        local.join("new.mkv").exists() && !local.join("old.mkv").exists()
    });
    Ok(())
}

#[test]
fn files_that_wait_for_a_name_are_not_a_download() -> io::Result<()> {
    let mut library = Library::new(41);
    let films = library.folder(0, "Films");
    library.file(films, "other.mkv", 10);
    let old = library.file(films, "film.mkv", 20);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    apply(&daemon, &add(&daemon, films, &local)?.token)?;
    let sizes = |name: &str| fs::metadata(local.join(name)).map_or(0, |file| file.len());
    wait("the files did not arrive", || {
        (sizes("film.mkv"), sizes("other.mkv")) == (20, 10)
    });
    thread::sleep(EVERY);
    end(&daemon, "Films")?;
    let second = lab.cloud.library(|library| {
        library.remove(old)?;
        library.file(films, "film.mkv", 30);
        io::Result::Ok(library.file(films, "Film.mkv", 40))
    })?;
    let added = add(&daemon, films, &local)?;
    assert_eq!(
        (added.present, added.download),
        (amount(1, 10), amount(0, 0))
    );
    assert_eq!(added.skipped, [(Skipped::Conflict, 2)]);
    apply(&daemon, &added.token)?;
    let plan = daemon.settled_plan("Films")?;
    let waits = plan.iter().filter(|item| item.action == Action::SamePath);
    assert_eq!(waits.count(), 2, "{plan:?}");
    assert_eq!(sizes("film.mkv"), 20);
    lab.cloud
        .library(|library| library.rename(second, "second.mkv"))?;
    wait("the files still wait", || {
        (sizes("film.mkv"), sizes("second.mkv")) == (30, 40)
    });
    Ok(())
}

#[test]
fn a_file_with_a_hard_link_counts_as_here() -> io::Result<()> {
    let mut library = Library::new(43);
    let films = library.folder(0, "Films");
    let file = library.file(films, "old.mkv", 40);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    apply(&daemon, &add(&daemon, films, &local)?.token)?;
    wait("the file did not arrive", || local.join("old.mkv").exists());
    thread::sleep(EVERY);
    end(&daemon, "Films")?;
    fs::hard_link(local.join("old.mkv"), local.with_file_name("link"))?;
    for name in ["old.mkv", "new.mkv"] {
        lab.cloud.library(|library| library.rename(file, name))?;
        let added = add(&daemon, films, &local)?;
        assert_eq!(added.skipped, []);
        assert_eq!(
            (added.present, added.download),
            (amount(1, 40), amount(0, 0))
        );
    }
    Ok(())
}

/// Sync does not replace such a file, so its new version is not here and does not arrive.
#[test]
fn a_new_version_of_a_file_with_a_hard_link_does_not_count_as_here() -> io::Result<()> {
    let mut library = Library::new(59);
    let films = library.folder(0, "Films");
    let other = library.folder(films, "Other");
    let file = library.file(films, "old.mkv", 40);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    apply(&daemon, &add(&daemon, films, &local)?.token)?;
    wait("the file did not arrive", || local.join("old.mkv").exists());
    thread::sleep(EVERY);
    end(&daemon, "Films")?;
    fs::hard_link(local.join("old.mkv"), local.with_file_name("link"))?;
    lab.cloud.library(|library| library.rewrite(file, 70))?;
    for step in 0..3 {
        lab.cloud.library(|library| match step {
            0 => Ok(()),
            1 => library.rename(file, "new.mkv"),
            _ => library.move_to(file, other),
        })?;
        let added = add(&daemon, films, &local)?;
        assert_eq!(
            (added.present, added.download),
            (amount(0, 0), amount(0, 0)),
            "{step}"
        );
        assert_eq!(added.skipped, [(Skipped::Conflict, 1)], "{step}");
    }
    Ok(())
}

/// What the summary promises arrives, and the next summary counts it as here.
#[test]
fn only_one_of_two_folders_with_one_name_is_a_download() -> io::Result<()> {
    let mut library = Library::new(61);
    let films = library.folder(0, "Films");
    for name in ["a", "b"] {
        let show = library.folder(films, "Show");
        let season = library.folder(show, "Season 1");
        for (folder, part) in [(show, 1), (season, 2), (season, 3)] {
            library.file(folder, format!("{name}{part}.mkv"), 40);
        }
    }
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((1, EVERY));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let added = add(&daemon, films, &local)?;
    assert_eq!(
        (added.present, added.download),
        (amount(0, 0), amount(3, 120))
    );
    assert_eq!(added.skipped, [(Skipped::Name, 3)]);
    apply(&daemon, &added.token)?;
    wait("the files did not arrive", || {
        let files = ["a1.mkv", "Season 1/a2.mkv", "Season 1/a3.mkv"];
        let mut files = files.iter();
        files.all(|name| local.join("Show").join(name).exists())
    });
    thread::sleep(EVERY);
    end(&daemon, "Films")?;
    let added = add(&daemon, films, &local)?;
    assert_eq!(
        (added.present, added.download),
        (amount(3, 120), amount(0, 0))
    );
    assert_eq!(added.skipped, [(Skipped::Name, 3)]);
    Ok(())
}

/// A file that Sync is about to rename takes the name of the new folder.
#[test]
fn a_folder_that_loses_its_name_to_a_renamed_file_is_not_a_download() -> io::Result<()> {
    let mut library = Library::new(47);
    let films = library.folder(0, "Films");
    let file = library.file(films, "old", 40);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    apply(&daemon, &add(&daemon, films, &local)?.token)?;
    wait("the file did not arrive", || local.join("old").exists());
    thread::sleep(EVERY);
    end(&daemon, "Films")?;
    lab.cloud.library(|library| {
        library.rename(file, "Show")?;
        let folder = library.folder(films, "Show");
        library.file(folder, "in.mkv", 50);
        let other = library.folder(films, "Other");
        library.file(other, "Show", 60);
        io::Result::Ok(())
    })?;
    let added = add(&daemon, films, &local)?;
    assert_eq!(
        (added.present, added.download),
        (amount(1, 40), amount(1, 60))
    );
    assert_eq!(added.skipped, [(Skipped::Name, 1)]);
    apply(&daemon, &added.token)?;
    wait("the files did not arrive", || {
        local.join("Show").is_file() && local.join("Other/Show").exists()
    });
    Ok(())
}

#[test]
fn a_new_version_of_a_deleted_file_counts_as_a_download() -> io::Result<()> {
    let mut library = Library::new(53);
    let films = library.folder(0, "Films");
    let ids = ["a.mkv", "b.mkv", "c.mkv"].map(|name| library.file(films, name, 40));
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    apply(&daemon, &add(&daemon, films, &local)?.token)?;
    wait("the files did not arrive", || {
        local.join("a.mkv").exists() && local.join("b.mkv").exists() && local.join("c.mkv").exists()
    });
    thread::sleep(EVERY);
    end(&daemon, "Films")?;
    fs::remove_file(local.join("a.mkv"))?;
    fs::remove_file(local.join("b.mkv"))?;
    fs::create_dir(local.join("Mine"))?;
    fs::rename(local.join("c.mkv"), local.join("Mine/c.mkv"))?;
    lab.cloud.library(|library| {
        library.rewrite(ids[0], 70)?;
        library.rewrite(ids[2], 90)
    })?;
    let added = add(&daemon, films, &local)?;
    assert_eq!(
        (added.present, added.download),
        (amount(0, 0), amount(1, 70))
    );
    let skipped = [(Skipped::Conflict, 1), (Skipped::Deleted, 1)];
    assert_eq!(added.skipped, skipped);
    apply(&daemon, &added.token)?;
    wait("the new version did not arrive", || {
        fs::metadata(local.join("a.mkv")).is_ok_and(|file| file.len() == 70)
    });
    thread::sleep(EVERY * 3);
    assert!(!local.join("b.mkv").exists() && !local.join("c.mkv").exists());
    Ok(())
}

#[test]
fn files_in_a_folder_that_put_io_renamed_count_as_here() -> io::Result<()> {
    let mut library = Library::new(39);
    let films = library.folder(0, "Films");
    let old = library.folder(films, "Old");
    library.file(old, "a.mkv", 40);
    library.file(old, "b.mkv", 50);
    let changed = library.file(old, "c.mkv", 60);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    apply(&daemon, &add(&daemon, films, &local)?.token)?;
    wait("the files did not arrive", || {
        ["a.mkv", "b.mkv", "c.mkv"]
            .iter()
            .all(|name| local.join("Old").join(name).exists())
    });
    thread::sleep(EVERY);
    end(&daemon, "Films")?;
    lab.cloud.library(|library| {
        library.file(old, "new.mkv", 7);
        library.rewrite(changed, 61)?;
        library.rename(old, "New")
    })?;
    let added = add(&daemon, films, &local)?;
    assert_eq!(added.skipped, []);
    assert_eq!(
        (added.present, added.download),
        (amount(2, 90), amount(2, 68))
    );
    apply(&daemon, &added.token)?;
    wait("the folder did not get its new name", || {
        ["a.mkv", "b.mkv", "new.mkv"]
            .iter()
            .all(|name| local.join("New").join(name).exists())
            && fs::metadata(local.join("New/c.mkv")).is_ok_and(|file| file.len() == 61)
    });
    thread::sleep(EVERY);
    end(&daemon, "Films")?;
    lab.cloud.library(|library| library.rename(old, "NEW"))?;
    let added = add(&daemon, films, &local)?;
    assert_eq!(added.skipped, [(Skipped::Name, 4)]);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn a_drive_with_an_unusable_format_is_refused() -> io::Result<()> {
    use std::process::Command as Process;
    struct Drive(PathBuf);
    impl Drop for Drive {
        fn drop(&mut self) {
            let _ = hdiutil(&["detach", "-force"], &self.0);
        }
    }
    fn hdiutil(args: &[&str], path: &Path) -> io::Result<()> {
        let mut command = Process::new("/usr/bin/hdiutil");
        let output = command.args(args).arg(path).output()?;
        match output.status.success() {
            true => Ok(()),
            false => Err(io::Error::other(format!("{output:?}"))),
        }
    }
    let mut library = Library::new(38);
    let films = library.folder(0, "Films");
    library.file(films, "a.mkv", 30);
    let lab = Lab::new(DAEMON, library)?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let before = fs::read(config(&lab))?;
    for (kind, format) in [("ExFAT", "ExFAT"), ("MS-DOS FAT32", "FAT")] {
        let base = lab.local(format)?;
        let (image, drive) = (base.join("drive.dmg"), base.join("drive"));
        fs::create_dir(&drive)?;
        hdiutil(&["create", "-quiet", "-size", "64m", "-fs", kind], &image)?;
        let mount = drive.to_str().expect("a path");
        hdiutil(
            &["attach", "-quiet", "-nobrowse", "-mountpoint", mount],
            &image,
        )?;
        let drive = Drive(drive);
        for local in [drive.0.clone(), drive.0.join("new/films")] {
            let format = format.into();
            assert_eq!(refused(&daemon, films, &local)?, Refusal::Drive { format });
        }
        let text = format!(
            "download_limit_kib = 100\n[folders.{ACCOUNT}.pairs.films]\nlocal = {:?}\nremote = {films}\nmode = 'download'\n",
            drive.0
        );
        let revision = daemon.call(Command::Snapshot)?.revision;
        let limit = daemon.call(Command::Snapshot)?.download_limit_kib;
        let config = text.replace("= 100\n", &format!("= {limit}\n"));
        let account = ACCOUNT;
        let error = daemon
            .call(Command::Preview {
                account,
                revision,
                config,
            })
            .expect_err("a refusal");
        assert!(
            error
                .to_string()
                .contains(&format!("because its format is {format}.")),
            "{error}"
        );
        assert!(!drive.0.join("new").exists() && !drive.0.join(".putio-sync-root").exists());
    }
    assert_eq!(fs::read(config(&lab))?, before);
    Ok(())
}
