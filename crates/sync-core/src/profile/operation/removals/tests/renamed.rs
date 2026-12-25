//! An edit of the settings file gives a pair another name or other folders.

use super::*;
use crate::profile::{SavePhase, Waiting};
use std::fs;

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
