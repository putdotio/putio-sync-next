use super::super::{Fetched, Goal, Outcome, Retry, Source, Started};
use super::Next;
use crate::folders::{Catalog, Entry, FileId};
use crate::planner::Version;
use crate::profile::Profile;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::SystemTime;

struct Pair {
    _temp: tempfile::TempDir,
    local: PathBuf,
    profile: Profile,
    catalog: Catalog,
}

fn listing(files: &[(u64, &str, &[u8])]) -> io::Result<Catalog> {
    let entries = files.iter().map(|&(id, name, bytes)| Entry {
        id: FileId::new(id),
        parent: FileId::ROOT,
        name: name.into(),
        directory: false,
        version: Some(Version::of(bytes)),
    });
    Catalog::new(7, entries)?.with_complete_trees(&[FileId::ROOT])
}

impl Pair {
    fn new(files: &[(u64, &str, &[u8])]) -> io::Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let (root, local) = (base.join("profile"), base.join("films"));
        std::fs::create_dir(&root)?;
        std::fs::create_dir(&local)?;
        std::fs::write(root.join("config.toml"), "download_limit_kib = 100\n")?;
        let mut pair = Self {
            _temp: temp,
            local,
            profile: Profile::open(&root)?,
            catalog: listing(files)?,
        };
        let films = format!(
            "[folders.7.pairs.films]\nlocal = {:?}\nremote = 0\nmode = 'download'\n",
            pair.local
        );
        pair.configure(&films)?;
        Ok(pair)
    }

    fn configure(&mut self, folders: &str) -> io::Result<()> {
        let (revision, limit) = self.profile.current()?;
        let config = format!("download_limit_kib = {limit}\n{folders}");
        let proposal = self.profile.preview(&self.catalog, revision, config)?;
        let token = proposal.token.clone();
        self.profile.apply(&self.catalog, &token, |_| Ok(()))
    }

    fn source(&self) -> io::Result<Source> {
        Source::new(self.catalog.clone(), Default::default())
    }

    fn survey(&mut self) -> io::Result<Vec<Next>> {
        let source = self.source()?;
        let read = || Source::new(self.catalog.clone(), Default::default());
        let survey = self.profile.survey(7, "films", &source, read, |_| Ok(()))?;
        Ok(survey.next.into())
    }

    fn request(&mut self, id: u64) -> io::Result<String> {
        let source = self.source()?;
        let request = self
            .profile
            .request_download(&source, "films", id, |_| Ok(()))?;
        Ok(request.expect("a request"))
    }

    fn fetch(&mut self, request: &str, bytes: &[u8]) -> io::Result<Fetched> {
        let read = || Source::new(self.catalog.clone(), Default::default());
        let now = SystemTime::now();
        match self
            .profile
            .start_fetch(7, request, now, read, |_| Ok(()))?
        {
            Started::Fetch(fetch) => Ok(fetch.run(|| false, |_, _, stage| stage.write_all(bytes))),
            Started::Settled(op) => panic!("nothing to fetch: {:?}", op.outcome),
        }
    }

    fn publish(&mut self, fetched: Fetched) -> io::Result<Outcome> {
        let read = || Source::new(self.catalog.clone(), Default::default());
        let now = SystemTime::now();
        let request = fetched.operation().id.clone();
        self.profile.finish_fetch(fetched, now, |_| Ok(()))?;
        let profile = &mut self.profile;
        profile.advance(7, &request, Goal::Verify, now, read, |_| Ok(()))?;
        let op = profile.advance(7, &request, Goal::Commit, now, read, |_| Ok(()))?;
        Ok(op.outcome)
    }
}

const FILES: [(u64, &str, &[u8]); 3] = [(2, "a", b"one"), (3, "b", b"two"), (4, "c", b"three")];

#[test]
fn neighbours_download_at_once_and_finish_in_any_order() -> io::Result<()> {
    let mut pair = Pair::new(&FILES)?;
    assert_eq!(pair.survey()?, FILES.map(|(id, ..)| Next::Download(id)));
    let requests = [pair.request(2)?, pair.request(3)?, pair.request(4)?];
    let mut fetched = Vec::new();
    for (request, (_, _, bytes)) in requests.iter().zip(FILES) {
        fetched.push(pair.fetch(request, bytes)?);
    }
    assert!(pair.survey()?.is_empty());
    std::fs::write(pair.local.join("notes"), b"user")?;
    while let Some(next) = fetched.pop() {
        assert!(matches!(pair.publish(next)?, Outcome::Committed(_)));
    }
    for (_, name, bytes) in FILES {
        assert_eq!(std::fs::read(pair.local.join(name))?, bytes);
    }
    assert!(pair.survey()?.is_empty());
    Ok(())
}

#[test]
fn a_failed_file_leaves_the_others_alone() -> io::Result<()> {
    let mut pair = Pair::new(&FILES)?;
    let failing = pair.request(2)?;
    let mut now = SystemTime::now();
    for attempt in 1..=3 {
        let read = || Source::new(pair.catalog.clone(), Default::default());
        let started = pair
            .profile
            .start_fetch(7, &failing, now, read, |_| Ok(()))?;
        let Started::Fetch(fetch) = started else {
            panic!("attempt {attempt} did not start");
        };
        let fetched = fetch.run(
            || false,
            |_, _, _| Err(Retry::stream_error(io::ErrorKind::ConnectionReset.into())),
        );
        assert!(pair.profile.finish_fetch(fetched, now, |_| Ok(())).is_err());
        let retry = pair.profile.operation(7, &failing)?.retry.expect("a retry");
        assert_eq!(retry.attempts, attempt);
        now = retry.after;
    }
    let next = pair.survey()?;
    let waiting = Next::Resume(failing);
    assert_eq!(next, [waiting, Next::Download(3), Next::Download(4)]);
    let request = pair.request(3)?;
    let fetched = pair.fetch(&request, b"two")?;
    assert!(matches!(pair.publish(fetched)?, Outcome::Committed(_)));
    Ok(())
}

#[test]
fn a_settings_change_keeps_a_running_download() -> io::Result<()> {
    let mut pair = Pair::new(&FILES)?;
    let request = pair.request(2)?;
    let fetched = pair.fetch(&request, b"one")?;
    let revision = pair.profile.current()?.0;
    pair.profile.set_limit(revision, 200, |_| Ok(()))?;
    assert!(matches!(pair.publish(fetched)?, Outcome::Committed(_)));
    Ok(())
}

#[test]
fn a_new_version_or_a_local_file_replaces_the_unfinished_request() -> io::Result<()> {
    let mut pair = Pair::new(&FILES[..1])?;
    let request = pair.request(2)?;
    drop(pair.fetch(&request, b"o")?);
    pair.catalog = listing(&[(2, "a", b"newer")])?;
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    let dropped = pair.profile.operation(7, &request)?;
    assert_eq!(dropped.outcome, Outcome::Dropped);

    let request = pair.request(2)?;
    std::fs::write(pair.local.join("a"), b"mine")?;
    assert!(pair.survey()?.is_empty());
    let dropped = pair.profile.operation(7, &request)?;
    assert_eq!(dropped.outcome, Outcome::Dropped);
    assert_eq!(std::fs::read(pair.local.join("a"))?, b"mine");
    std::fs::remove_file(pair.local.join("a"))?;
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    Ok(())
}

#[test]
fn a_cancelled_version_stays_cancelled() -> io::Result<()> {
    let mut pair = Pair::new(&FILES[..1])?;
    let request = pair.request(2)?;
    let read = || Source::new(pair.catalog.clone(), Default::default());
    pair.profile.cancel(7, &request, read, |_| Ok(()))?;
    assert!(pair.survey()?.is_empty());
    pair.catalog = listing(&[(2, "a", b"newer")])?;
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    Ok(())
}

#[test]
fn wrong_bytes_start_over_and_use_an_attempt() -> io::Result<()> {
    let mut pair = Pair::new(&FILES[..1])?;
    let request = pair.request(2)?;
    let fetched = pair.fetch(&request, b"bad")?;
    let now = SystemTime::now();
    assert!(pair.profile.finish_fetch(fetched, now, |_| Ok(())).is_err());
    let retry = pair.profile.operation(7, &request)?.retry.expect("a retry");
    assert_eq!(retry.attempts, 1);
    let read = || Source::new(pair.catalog.clone(), Default::default());
    let started = pair
        .profile
        .start_fetch(7, &request, retry.after, read, |_| Ok(()))?;
    let Started::Fetch(fetch) = started else {
        panic!("the second attempt did not start");
    };
    let fetched = fetch.run(
        || false,
        |_, offset, stage| {
            assert_eq!(offset, 0);
            stage.write_all(b"one")
        },
    );
    assert!(matches!(pair.publish(fetched)?, Outcome::Committed(_)));
    Ok(())
}

#[test]
fn a_removed_folder_pair_frees_its_requests() -> io::Result<()> {
    let mut pair = Pair::new(&FILES)?;
    let request = pair.request(2)?;
    pair.profile.drop_orphans(7)?;
    assert_eq!(
        pair.profile.operation(7, &request)?.outcome,
        Outcome::Intent
    );
    pair.configure("")?;
    pair.profile.drop_orphans(8)?;
    assert_eq!(
        pair.profile.operation(7, &request)?.outcome,
        Outcome::Intent
    );
    pair.profile.drop_orphans(7)?;
    assert_eq!(
        pair.profile.operation(7, &request)?.outcome,
        Outcome::Dropped
    );
    Ok(())
}
