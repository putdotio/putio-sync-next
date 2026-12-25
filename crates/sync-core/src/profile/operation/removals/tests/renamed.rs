//! A folder pair with a new name keeps what Sync knows about its files.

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
    fn arrives(&mut self, name: &str, id: u64, bytes: &[u8]) -> io::Result<()> {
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
        assert!(review.pairs.is_empty() && review.removed.is_empty());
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
        pair.arrives("films", id, bytes)?;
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
fn a_new_name_keeps_the_records_after_a_crash_at_any_step() -> io::Result<()> {
    use SavePhase::{Checked, Exchanged, Staged};
    for older in [false, true] {
        for crash in [None, Some(Staged), Some(Checked), Some(Exchanged)] {
            let case = format!("{older} {crash:?}");
            let (mut pair, request) = deleted()?;
            let films = pair.films();
            let cinema = films.replace("pairs.films", "pairs.cinema");
            if older {
                // The other commands do not carry records, so both names have some.
                pair.configure(&cinema)?;
                assert!(pair.next("cinema")?.contains(&Next::Download(2)));
                pair.arrives("cinema", 2, b"one")?;
                pair.configure(&films)?;
                fs::remove_file(pair.local.join("a"))?;
                assert!(!pair.next("films")?.contains(&Next::Download(2)));
            }
            assert_eq!(pair.edit(&cinema, crash).is_err(), crash.is_some());
            let mut pair = pair.reopen()?;
            let saved = !matches!(crash, Some(Staged));
            assert_eq!(pair.name()?, if saved { "cinema" } else { "films" });
            if !saved {
                assert_eq!(pair.next("films")?.len(), 1, "{case}");
                pair.edit(&cinema, None)?;
            }
            assert_eq!(pair.next("cinema")?.len(), 1, "{case}");
            if !older {
                assert_eq!(pair.next("cinema")?, [Next::Resume(request)], "{case}");
            }
            let mut pair = pair.reopen()?;
            assert!(!pair.next("cinema")?.contains(&Next::Download(2)), "{case}");
            assert!(!pair.local.join("a").exists());
            // And back again.
            pair.edit(&films, None)?;
            assert_eq!(pair.next("films")?.len(), 1, "{case}");
        }
    }
    Ok(())
}

#[test]
fn an_unfinished_download_goes_on_under_the_new_name() -> io::Result<()> {
    let (mut pair, request) = deleted()?;
    let staged = pair.fetch(&request, b"three")?;
    let cinema = pair.films().replace("pairs.films", "pairs.cinema");
    pair.edit(&cinema, None)?;
    // This worker ran during the change.
    pair.publish(staged)?;
    assert_eq!(fs::read(pair.local.join("c"))?, b"three");
    assert_eq!(pair.next("cinema")?, []);
    Ok(())
}
