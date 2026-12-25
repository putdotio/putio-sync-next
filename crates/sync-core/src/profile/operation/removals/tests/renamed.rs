//! An edit of the settings file gives a pair another name or other folders.

use super::*;
use crate::profile::{SavePhase, Waiting};
use std::fs;
use std::path::Path;

impl Pair {
    /// Survey the pair with this name.
    fn next(&mut self, name: &str) -> io::Result<Vec<Next>> {
        let source = self.source()?;
        let read = || Source::new(self.catalog.clone(), Default::default());
        let survey = self.profile.survey(7, name, &source, read, |_| Ok(()))?;
        Ok(survey.next.into())
    }

    /// Finish the only file that `name` still wants.
    fn gets(&mut self, name: &str, id: u64, bytes: &[u8]) -> io::Result<()> {
        let source = self.source()?;
        let profile = &mut self.profile;
        let request = profile.request_download(&source, name, id, |_| Ok(()))?;
        self.complete(&request.expect("a request"), bytes)?;
        Ok(())
    }

    /// Save this in the settings file, and accept the review.
    fn edit(&mut self, folders: &str, crash: Option<SavePhase>) -> io::Result<()> {
        let text = format!("download_limit_kib = 100\n{folders}");
        fs::write(self.profile.root.join("config.toml"), &text)?;
        assert_eq!(self.profile.waiting()?, Waiting::Folders(text.clone()));
        let review = self.profile.review(&self.catalog, text)?;
        assert_eq!((review.pairs.len(), review.removed.len()), (1, 1));
        assert!(review.pairs[0].again);
        self.profile.apply(&self.catalog, &review.token, |phase| {
            match crash == Some(phase) {
                true => Err(io::Error::other("crash")),
                false => Ok(()),
            }
        })
    }

    fn name(&self) -> io::Result<String> {
        let pairs = self.profile.download_pairs(7)?;
        Ok(pairs[0].0.clone())
    }
}

/// `a` was deleted by the user, `b` is here, and `c` is not finished.
fn deleted() -> io::Result<(Pair, String)> {
    let mut pair = Pair::new(&FILES)?;
    for (id, bytes) in [(2, b"one"), (3, b"two")] {
        pair.gets("films", id, bytes)?;
    }
    fs::remove_file(pair.local.join("a"))?;
    assert_eq!(pair.next("films")?, [Next::Download(4)]);
    let request = pair.request(4)?;
    let fetched = pair.fetch(&request, b"thr")?;
    let now = SystemTime::now();
    let _ = pair.profile.finish_fetch(fetched, now, |_| Ok(()));
    Ok((pair, request))
}

#[test]
fn a_crash_leaves_the_old_settings_or_the_new_ones() -> io::Result<()> {
    use SavePhase::{Exchanged, Staged};
    for crash in [None, Some(Staged), Some(Exchanged)] {
        let (mut pair, _) = deleted()?;
        let films = pair.films();
        let cinema = films.replace("pairs.films", "pairs.cinema");
        assert_eq!(pair.edit(&cinema, crash).is_err(), crash.is_some());
        let mut pair = pair.reopen()?;
        if crash == Some(Staged) {
            assert_eq!(pair.name()?, "films");
            // The file that the user deleted stays away until the new name counts.
            assert!(!pair.next("films")?.contains(&Next::Download(2)));
            pair.edit(&cinema, None)?;
        }
        assert_eq!(pair.name()?, "cinema");
        assert!(
            pair.next("cinema")?.contains(&Next::Download(2)),
            "{crash:?}"
        );
        pair.gets("cinema", 2, b"one")?;
        pair.gets("cinema", 4, b"three")?;
        assert_eq!(fs::read(pair.local.join("a"))?, b"one");
        assert_eq!(fs::read(pair.local.join("b"))?, b"two");
        assert_eq!(fs::read(pair.local.join("c"))?, b"three");
    }
    Ok(())
}

#[test]
fn a_download_of_the_old_name_never_arrives() -> io::Result<()> {
    let (mut pair, request) = deleted()?;
    let read = || Source::new(pair.catalog.clone(), Default::default());
    let now = pair.ready(&request)?;
    let started = pair
        .profile
        .start_fetch(7, &request, now, read, |_| Ok(()))?;
    let Started::Fetch(fetch) = started else {
        panic!("the file is here already");
    };
    let cinema = pair.films().replace("pairs.films", "pairs.cinema");
    pair.edit(&cinema, None)?;
    let write = |_: &Operation, offset: u64, stage: &mut Stage<'_>| {
        stage.write_all(&b"three"[offset as usize..])
    };
    let late = fetch.run(|| false, write);
    assert!(pair.publish(late).is_err());
    assert!(!pair.local.join("c").exists());
    pair.gets("cinema", 4, b"three")?;
    assert_eq!(fs::read(pair.local.join("c"))?, b"three");
    Ok(())
}

#[test]
fn only_a_new_name_for_the_same_folders_keeps_the_pause() -> io::Result<()> {
    let (mut pair, _) = deleted()?;
    let films = pair.films();
    let revision = pair.profile.current()?.0;
    let shows = Entry {
        id: FileId::new(9),
        parent: FileId::ROOT,
        name: "Shows".into(),
        directory: true,
        version: None,
    };
    pair.profile.pause(&pair.catalog, revision, "films", true)?;
    let here = format!("{:?}", pair.local);
    let other = format!("{:?}", pair.local.with_file_name("other"));
    let remote = films
        .lines()
        .find(|line| line.starts_with("remote"))
        .expect("a folder");
    let cinema = films.replace("pairs.films", "pairs.cinema");
    let more = Catalog::new(7, [shows])?.with_complete_trees(&[FileId::ROOT])?;
    for (text, paused) in [
        (cinema.clone(), true),
        (cinema.replace(&here, &other), false),
        (cinema.replace(remote, "remote = 9"), false),
        (films.replace(&here, &other), true),
        (films.replace(remote, "remote = 9"), true),
    ] {
        let text = format!("download_limit_kib = 100\n{text}");
        fs::write(pair.profile.root.join("config.toml"), &text)?;
        let review = pair.profile.review(&more, text.clone())?;
        assert_eq!(review.pairs[0].paused, paused, "{text}");
    }
    Ok(())
}

#[test]
fn several_new_folders_may_be_missing_but_never_share_a_place() -> io::Result<()> {
    let mut pair = Pair::new(&[])?;
    let films = pair.films();
    let folder = |id, name: &str| Entry {
        id: FileId::new(id),
        parent: FileId::ROOT,
        name: name.into(),
        directory: true,
        version: None,
    };
    let entries = [folder(5, "Shows"), folder(6, "Music")];
    pair.catalog =
        Catalog::new(7, entries)?.with_complete_trees(&[FileId::new(5), FileId::new(6)])?;
    let base = pair.local.with_file_name("new");
    let table = |name: &str, local: &str, remote: u64| {
        let local = base.join(local);
        format!(
            "[folders.7.pairs.{name}]\nlocal = {local:?}\nremote = {remote}\nmode = 'download'\n"
        )
    };
    for (first, second, refused) in [
        ("shows", "music", false),
        ("shows", "shows/music", true),
        ("shows", "Shows", cfg!(target_os = "macos")),
    ] {
        let text = format!(
            "download_limit_kib = 100\n{}{}",
            table("shows", first, 5),
            table("music", second, 6)
        );
        assert!(!text.contains(&films));
        fs::write(pair.profile.root.join("config.toml"), &text)?;
        let review = pair.profile.review(&pair.catalog, text);
        assert_eq!(review.is_err(), refused, "{first} {second}");
        if let Ok(review) = review {
            assert_eq!(review.removed.len(), 1);
            assert!(review.pairs.iter().all(|pair| pair.added.create));
        }
        assert!(!base.exists());
    }
    Ok(())
}

#[test]
fn only_arrivals_of_sync_keep_a_preview() -> io::Result<()> {
    for (case, applies) in [
        ("arrived", true),
        ("another put.io folder", true),
        ("two-way", true),
        ("edited", false),
        ("a file of the user", false),
        ("a folder of the user", false),
        ("in the way", false),
        ("an edit of the settings", false),
    ] {
        let mut pair = Pair::new(&[])?;
        let folder = |id, parent, name: &str| Entry {
            id: FileId::new(id),
            parent: FileId::new(parent),
            name: name.into(),
            directory: true,
            version: None,
        };
        let file = |id, parent, name: &str, bytes: &[u8]| Entry {
            directory: false,
            version: Some(Version::of(bytes)),
            ..folder(id, parent, name)
        };
        let entries = [
            folder(1, 0, "Films"),
            folder(2, 1, "Show"),
            file(3, 2, "a", b"one"),
            folder(4, 0, "Other"),
            file(5, 4, "b", b"two"),
            folder(6, 0, "Twin"),
            folder(7, 6, "show"),
            file(8, 7, "A", b"new"),
        ];
        let trees = [1, 4, 6].map(FileId::new);
        pair.catalog = Catalog::new(7, entries)?.with_complete_trees(&trees)?;
        let films = pair.films().replace("remote = 0", "remote = 1");
        pair.configure(&films)?;
        let edited = match case {
            "two-way" => films.replace("download'", "two-way'"),
            "another put.io folder" => films.replace("remote = 1", "remote = 4"),
            "in the way" => films.replace("remote = 1", "remote = 6"),
            _ => films.replace("pairs.films", "pairs.cinema"),
        };
        let text = format!("download_limit_kib = 100\n{edited}");
        let config = pair.profile.root.join("config.toml");
        fs::write(&config, &text)?;
        let token = pair.profile.review(&pair.catalog, text.clone())?.token;
        pair.gets("films", 3, b"one")?;
        match case {
            "edited" => fs::write(pair.local.join("Show/a"), "two")?,
            "a file of the user" => fs::write(pair.local.join("Show/mine"), "one")?,
            "a folder of the user" => fs::create_dir(pair.local.join("Mine"))?,
            "an edit of the settings" => fs::write(&config, text + "# mine\n")?,
            _ => (),
        }
        let before = pair.profile.active.clone();
        let result = pair.profile.apply(&pair.catalog, &token, |_| Ok(()));
        assert_eq!(result.is_ok(), applies, "{case}: {result:?}");
        assert_eq!(pair.profile.active != before, applies, "{case}");
    }
    Ok(())
}

#[test]
fn an_edit_right_before_the_save_ends_it() -> io::Result<()> {
    let (mut pair, _) = deleted()?;
    let before = pair.profile.active.clone();
    let text = before.clone() + "# next\n";
    fs::write(pair.profile.root.join("config.toml"), "mine")?;
    let bindings = pair.profile.bindings.clone();
    let profile = &mut pair.profile;
    let error = profile.save(text.clone(), text, bindings, |_| Ok(()));
    assert!(
        error
            .unwrap_err()
            .to_string()
            .starts_with("Preview expired.")
    );
    assert_eq!(pair.profile.active, before);
    Ok(())
}

#[test]
fn new_folders_on_one_drive_share_its_space() -> io::Result<()> {
    let mut pair = Pair::new(&[])?;
    let drive = fs::File::open(&pair.local)?;
    let size = crate::folders::free(&drive)? / 3 * 2;
    let folder = |id, name: &str| Entry {
        id: FileId::new(id),
        parent: FileId::ROOT,
        name: name.into(),
        directory: true,
        version: None,
    };
    let file = |id, parent| Entry {
        parent: FileId::new(parent),
        directory: false,
        version: Some(Version { size, crc32: 1 }),
        ..folder(id, "a")
    };
    let entries = [
        folder(1, "Shows"),
        folder(2, "Music"),
        file(3, 1),
        file(4, 2),
    ];
    pair.catalog = Catalog::new(7, entries)?.with_complete_trees(&[FileId::ROOT])?;
    for (names, fits) in [(&["shows"][..], true), (&["shows", "music"], false)] {
        let mut text = pair.profile.active.clone();
        for (name, remote) in names.iter().zip(1..) {
            let local = pair.local.with_file_name(name);
            text =
                crate::folders::with_pair(&text, 7, name, local.to_str().expect("a path"), remote);
        }
        let text = text
            .replace("remote = 0", "remote = 9")
            .replace("pairs.films", "pairs.gone");
        let text = text
            .split("[folders.7.pairs.gone]")
            .map(|part| part.split_once("\n\n").map_or(part, |(_, rest)| rest));
        let text = format!(
            "download_limit_kib = 100\n\n{}",
            text.skip(1).collect::<String>()
        );
        fs::write(pair.profile.root.join("config.toml"), &text)?;
        let review = pair.profile.review(&pair.catalog, text)?;
        assert_eq!(review.pairs.len(), names.len());
        assert!(review.pairs.iter().all(|pair| pair.added.fits == fits));
    }
    Ok(())
}

/// `/Films` with the small file 3, and one file of these sizes in `/Shows` and `/Music`.
fn sized(shows: u64, music: u64) -> io::Result<Catalog> {
    let folder = |id, name: &str| Entry {
        id: FileId::new(id),
        parent: FileId::ROOT,
        name: name.into(),
        directory: true,
        version: None,
    };
    let file = |id, parent, version| Entry {
        parent: FileId::new(parent),
        directory: false,
        version: Some(version),
        ..folder(id, "a")
    };
    let entries = [
        folder(1, "Films"),
        folder(2, "Shows"),
        folder(4, "Music"),
        file(3, 1, Version::of(b"one")),
        file(
            5,
            2,
            Version {
                size: shows,
                crc32: 1,
            },
        ),
        file(
            6,
            4,
            Version {
                size: music,
                crc32: 1,
            },
        ),
    ];
    Catalog::new(7, entries)?.with_complete_trees(&[1, 2, 4].map(FileId::new))
}

/// The names of the pairs in this review, and whether each fits.
fn fits(pair: &mut Pair, tables: &[(&str, &Path, u64)]) -> io::Result<Vec<(String, bool)>> {
    let tables = tables.iter().map(|(name, local, remote)| {
        format!(
            "[folders.7.pairs.{name}]\nlocal = {local:?}\nremote = {remote}\nmode = 'download'\n"
        )
    });
    let text = format!("download_limit_kib = 100\n{}", tables.collect::<String>());
    fs::write(pair.profile.root.join("config.toml"), &text)?;
    let review = pair.profile.review(&pair.catalog, text)?;
    let pairs = review.pairs.into_iter();
    Ok(pairs
        .map(|pair| (pair.added.name, pair.added.fits))
        .collect())
}

#[test]
fn a_pair_without_downloads_fits_beside_a_folder_that_is_too_large() -> io::Result<()> {
    let mut pair = Pair::new(&[])?;
    let free = crate::folders::free(&fs::File::open(&pair.local)?)?;
    pair.catalog = sized(free * 2, 1)?;
    let films = pair.films().replace("remote = 0", "remote = 1");
    pair.configure(&films)?;
    pair.gets("films", 3, b"one")?;
    let (local, shows) = (pair.local.clone(), pair.local.with_file_name("shows"));
    let seen = fits(&mut pair, &[("cinema", &local, 1), ("shows", &shows, 2)])?;
    assert_eq!(seen, [("cinema".into(), true), ("shows".into(), false)]);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn folders_on_two_drives_each_have_their_own_space() -> io::Result<()> {
    let mut pair = Pair::new(&[])?;
    let other = tempfile::tempdir_in("/dev/shm")?;
    let most =
        |path: &Path| Ok::<_, io::Error>(crate::folders::free(&fs::File::open(path)?)? / 3 * 2);
    pair.catalog = sized(most(&pair.local)?, most(other.path())?)?;
    let shows = pair.local.with_file_name("shows");
    let music = other.path().canonicalize()?.join("music");
    let seen = fits(&mut pair, &[("music", &music, 4), ("shows", &shows, 2)])?;
    assert_eq!(seen, [("music".into(), true), ("shows".into(), true)]);
    Ok(())
}
