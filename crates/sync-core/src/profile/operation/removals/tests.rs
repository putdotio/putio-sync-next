use super::super::stage::volume::OTHER_DEVICE;
use super::super::{Boundary, Fetched, Goal, Operation, Outcome, Retry, Source, Stage, Started};
use super::{Next, Survey};
use crate::folders::{Catalog, Entry, FileId};
use crate::planner::Version;
use crate::profile::Profile;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::SystemTime;

mod deleted;
mod folders;
mod left;
mod moved;
mod places;
mod renamed;
mod renewed;
mod stages;

pub(in crate::profile::operation) struct Pair {
    pub _temp: tempfile::TempDir,
    pub local: PathBuf,
    pub profile: Profile,
    pub catalog: Catalog,
}

/// Files in the folder `Shows/Old`.
fn nested(files: &[(u64, &str, &[u8])]) -> io::Result<Catalog> {
    let folder = |id, parent, name: &str| Entry {
        id: FileId::new(id),
        parent: FileId::new(parent),
        name: name.into(),
        directory: true,
        version: None,
    };
    let mut entries = vec![folder(90, 0, "Shows"), folder(91, 90, "Old")];
    entries.extend(files.iter().map(|&(id, name, bytes)| Entry {
        id: FileId::new(id),
        parent: FileId::new(91),
        name: name.into(),
        directory: false,
        version: Some(Version::of(bytes)),
    }));
    Catalog::new(7, entries)?.with_complete_trees(&[FileId::ROOT])
}

pub(in crate::profile::operation) fn listing(files: &[(u64, &str, &[u8])]) -> io::Result<Catalog> {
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
    pub fn new(files: &[(u64, &str, &[u8])]) -> io::Result<Self> {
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
        let films = pair.films();
        pair.configure(&films)?;
        Ok(pair)
    }

    pub fn films(&self) -> String {
        format!(
            "[folders.7.pairs.films]\nlocal = {:?}\nremote = 0\nmode = 'download'\n",
            self.local
        )
    }

    pub fn configure(&mut self, folders: &str) -> io::Result<()> {
        let (revision, limit) = self.profile.current()?;
        let config = format!("download_limit_kib = {limit}\n{folders}");
        let proposal = self.profile.preview(&self.catalog, revision, config)?;
        let token = proposal.token.clone();
        self.apply(&token)
    }

    fn apply(&mut self, token: &str) -> io::Result<()> {
        self.change(|pair| pair.profile.apply(&pair.catalog, token, |_| Ok(())))
    }

    pub fn pause_for_update(&mut self) -> io::Result<()> {
        let revision = self.profile.current()?.0;
        self.change(|pair| pair.profile.pause(&pair.catalog, revision, "films", true))
    }

    fn change(&mut self, change: impl Fn(&mut Self) -> io::Result<()>) -> io::Result<()> {
        for _ in 0..8 {
            let Err(error) = change(self) else {
                return Ok(());
            };
            let read = error.downcast::<super::SettingsRead>()?;
            self.check(read)?;
        }
        panic!("settings never settled")
    }

    fn check(&self, read: super::SettingsRead) -> io::Result<()> {
        let file = std::thread::spawn(move || read.check(|| false))
            .join()
            .unwrap()?;
        self.profile.checked_file(file);
        Ok(())
    }

    pub fn source(&self) -> io::Result<Source> {
        Source::new(self.catalog.clone(), Default::default())
    }

    pub fn survey(&mut self) -> io::Result<Vec<Next>> {
        let survey = self.survey_apart()?;
        self.clean()?;
        Ok(survey.next.into())
    }

    fn survey_once(&mut self) -> io::Result<Survey> {
        let source = self.source()?;
        let read = || Source::new(self.catalog.clone(), Default::default());
        self.profile.survey(7, "films", &source, read, |_| Ok(()))
    }

    /// Survey like the daemon: when updates were interrupted, let a worker read their files, undo
    /// them and survey again.
    fn survey_apart(&mut self) -> io::Result<Survey> {
        let survey = self.survey_once()?;
        if !survey.undoing {
            return Ok(survey);
        }
        for next in survey.next {
            let Next::Resume(request) = next else {
                panic!("{next:?} before an undo");
            };
            let fetched = self.fetch_apart(&request, b"unused")?;
            // The next survey reports why an update is stuck.
            let now = SystemTime::now();
            let _ = self.profile.finish_fetch(fetched, now, |_| Ok(()));
        }
        let survey = self.survey_once()?;
        assert!(!survey.undoing);
        Ok(survey)
    }

    /// Delete staged files like the daemon, one step after the other.
    fn clean(&mut self) -> io::Result<()> {
        while self.profile.clean_stages(7, |_| Ok(()))? {}
        Ok(())
    }

    pub(in crate::profile::operation) fn request(&mut self, id: u64) -> io::Result<String> {
        let source = self.source()?;
        let request = self
            .profile
            .request_download(&source, "films", id, |_| Ok(()))?;
        Ok(request.expect("a request"))
    }

    pub fn fetch(&mut self, request: &str, bytes: &[u8]) -> io::Result<Fetched> {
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

    /// The first moment at which this request may continue.
    fn ready(&self, request: &str) -> io::Result<SystemTime> {
        let retry = self.profile.operation(7, request)?.retry;
        let after = retry.and_then(|retry| retry.automatic_after());
        Ok(SystemTime::now().max(after.unwrap_or(SystemTime::UNIX_EPOCH)))
    }

    pub fn publish(&mut self, fetched: Fetched) -> io::Result<Outcome> {
        let request = fetched.operation().id.clone();
        let now = self.ready(&request)?;
        self.profile.finish_fetch(fetched, now, |_| Ok(()))?;
        self.commit(&request)
    }

    fn commit(&mut self, request: &str) -> io::Result<Outcome> {
        let read = || Source::new(self.catalog.clone(), Default::default());
        let now = self.ready(request)?;
        let profile = &mut self.profile;
        profile.advance(7, request, Goal::Verify, now, read, |_| Ok(()))?;
        let op = profile.advance(7, request, Goal::Commit, now, read, |_| Ok(()))?;
        Ok(op.outcome)
    }

    /// Fetch what is missing, if anything, and publish the file.
    pub(in crate::profile::operation) fn complete(
        &mut self,
        request: &str,
        bytes: &[u8],
    ) -> io::Result<Outcome> {
        let read = || Source::new(self.catalog.clone(), Default::default());
        let now = self.ready(request)?;
        let profile = &mut self.profile;
        let started = profile.start_fetch(7, request, now, read, |_| Ok(()))?;
        let Started::Fetch(fetch) = started else {
            return self.commit(request);
        };
        let write = |_: &Operation, offset: u64, stage: &mut Stage<'_>| {
            stage.write_all(&bytes[usize::try_from(offset).expect("an offset")..])
        };
        self.publish(fetch.run(|| false, write))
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

#[test]
fn a_download_creates_its_folder_but_not_one_that_the_user_removed() -> io::Result<()> {
    let mut pair = Pair::new(&[])?;
    pair.catalog = nested(&FILES[..1])?;
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    let request = pair.request(2)?;
    let fetched = pair.fetch(&request, b"one")?;
    assert!(matches!(pair.publish(fetched)?, Outcome::Committed(_)));
    let folder = pair.local.join("Shows/Old");
    assert_eq!(std::fs::read(folder.join("a"))?, b"one");

    pair.catalog = nested(&FILES)?;
    assert_eq!(pair.survey()?, [Next::Download(3), Next::Download(4)]);
    std::fs::remove_dir_all(pair.local.join("Shows"))?;
    for id in [3, 4] {
        let source = pair.source()?;
        let request = pair
            .profile
            .request_download(&source, "films", id, |_| Ok(()))?;
        assert_eq!(request, None);
    }
    assert!(!pair.local.join("Shows").try_exists()?);
    assert_eq!(pair.survey()?, []);

    std::fs::create_dir_all(&folder)?;
    assert_eq!(pair.survey()?, [Next::Download(3), Next::Download(4)]);
    let request = pair.request(3)?;
    let fetched = pair.fetch(&request, b"two")?;
    assert!(matches!(pair.publish(fetched)?, Outcome::Committed(_)));
    assert_eq!(std::fs::read(folder.join("b"))?, b"two");
    Ok(())
}

#[test]
fn a_download_never_follows_a_link_or_enters_another_sync_folder() -> io::Result<()> {
    let mut pair = Pair::new(&[])?;
    pair.catalog = nested(&FILES[..1])?;
    let outside = pair.local.with_file_name("outside");
    std::fs::create_dir_all(outside.join("Old"))?;
    let shows = pair.local.join("Shows");
    std::os::unix::fs::symlink(&outside, &shows)?;
    let source = pair.source()?;
    let request = |pair: &mut Pair| {
        let profile = &mut pair.profile;
        profile.request_download(&source, "films", 2, |_| Ok(()))
    };
    assert!(request(&mut pair).is_err());
    assert_eq!(std::fs::read_dir(outside.join("Old"))?.count(), 0);

    std::fs::remove_file(&shows)?;
    std::fs::create_dir_all(shows.join("Old"))?;
    std::fs::write(shows.join(".putio-sync-root"), "0".repeat(32))?;
    assert!(request(&mut pair).is_err());
    std::fs::remove_dir(shows.join("Old"))?;
    assert!(request(&mut pair).is_err());
    assert!(!shows.join("Old").try_exists()?);
    std::fs::remove_file(shows.join(".putio-sync-root"))?;
    assert!(request(&mut pair)?.is_some());
    Ok(())
}

#[test]
fn a_download_ignores_what_happens_in_other_folders() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut pair = Pair::new(&[])?;
    pair.catalog = nested(&FILES[..1])?;
    let request = pair.request(2)?;
    let other = pair.local.join("Private");
    std::fs::create_dir(&other)?;
    std::fs::set_permissions(&other, PermissionsExt::from_mode(0o000))?;
    let fetched = pair.fetch(&request, b"one")?;
    let published = pair.publish(fetched);
    std::fs::set_permissions(&other, PermissionsExt::from_mode(0o700))?;
    assert!(matches!(published?, Outcome::Committed(_)));
    Ok(())
}

#[test]
fn a_two_way_folder_pair_never_gets_an_automatic_download() -> io::Result<()> {
    let mut pair = Pair::new(&FILES)?;
    let request = pair.request(2)?;
    let fetched = pair.fetch(&request, b"one")?;
    let two_way = format!(
        "[folders.7.pairs.films]\nlocal = {:?}\nremote = 0\nmode = 'two-way'\n",
        pair.local
    );
    pair.configure(&two_way)?;
    assert!(pair.publish(fetched).is_err());
    assert!(!pair.local.join("a").try_exists()?);
    let source = pair.source()?;
    let profile = &mut pair.profile;
    assert!(
        profile
            .request_download(&source, "films", 3, |_| Ok(()))
            .is_err()
    );
    profile.drop_orphans(7)?;
    assert_eq!(profile.operation(7, &request)?.outcome, Outcome::Dropped);
    Ok(())
}

#[test]
fn the_same_name_in_two_folders_downloads_at_once() -> io::Result<()> {
    let mut pair = Pair::new(&[])?;
    let folder = |id, name: &str| Entry {
        id: FileId::new(id),
        parent: FileId::ROOT,
        name: name.into(),
        directory: true,
        version: None,
    };
    let file = |id, parent| Entry {
        id: FileId::new(id),
        parent: FileId::new(parent),
        name: "poster.jpg".into(),
        directory: false,
        version: Some(Version::of(b"one")),
    };
    let entries = [folder(90, "A"), folder(91, "B"), file(2, 90), file(3, 91)];
    pair.catalog = Catalog::new(7, entries)?.with_complete_trees(&[FileId::ROOT])?;
    let requests = [pair.request(2)?, pair.request(3)?];
    for request in requests {
        let fetched = pair.fetch(&request, b"one")?;
        assert!(matches!(pair.publish(fetched)?, Outcome::Committed(_)));
    }
    assert_eq!(std::fs::read(pair.local.join("B/poster.jpg"))?, b"one");
    Ok(())
}

#[test]
fn an_unrecorded_stage_or_a_deleted_folder_starts_a_new_request() -> io::Result<()> {
    let mut pair = Pair::new(&[])?;
    pair.catalog = nested(&FILES[..1])?;
    let request = pair.request(2)?;
    assert_eq!(pair.survey()?, [Next::Resume(request.clone())]);
    let read = || Source::new(pair.catalog.clone(), Default::default());
    let crashed = |phase| match phase {
        Boundary::Created => Err(io::Error::other("crash")),
        _ => Ok(()),
    };
    let now = SystemTime::now();
    let started = pair.profile.start_fetch(7, &request, now, read, crashed);
    assert!(started.is_err());
    assert_eq!(pair.survey()?, [Next::Download(2)]);

    let request = pair.request(2)?;
    std::fs::remove_dir_all(pair.local.join("Shows"))?;
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    let outcome = pair.profile.operation(7, &request)?.outcome;
    assert_eq!(outcome, Outcome::Dropped);
    let request = pair.request(2)?;
    let fetched = pair.fetch(&request, b"one")?;
    assert!(matches!(pair.publish(fetched)?, Outcome::Committed(_)));
    Ok(())
}

#[test]
fn a_cut_download_that_moves_forward_never_runs_out_of_attempts() -> io::Result<()> {
    let mut pair = Pair::new(&[(2, "a", b"twelve bytes")])?;
    let request = pair.request(2)?;
    let mut now = SystemTime::now();
    for bytes in [&b"twe"[..], b"lve", b" by", b"te", b"", b""] {
        let read = || Source::new(pair.catalog.clone(), Default::default());
        let started = pair
            .profile
            .start_fetch(7, &request, now, read, |_| Ok(()))?;
        let Started::Fetch(fetch) = started else {
            panic!("nothing to fetch");
        };
        let fetched = fetch.run(
            || false,
            |_, _, stage| {
                stage.write_all(bytes)?;
                Err(Retry::stream_error(io::ErrorKind::TimedOut.into()))
            },
        );
        assert!(pair.profile.finish_fetch(fetched, now, |_| Ok(())).is_err());
        let retry = pair.profile.operation(7, &request)?.retry.expect("a retry");
        assert_eq!(retry.automatic_after().is_none(), retry.attempts == 3);
        if !bytes.is_empty() {
            assert_eq!(retry.attempts, 1);
        }
        now = retry.after;
    }
    let retry = pair.profile.operation(7, &request)?.retry;
    assert_eq!(retry.map(|retry| retry.attempts), Some(3));
    Ok(())
}

impl Pair {
    pub fn reopen(self) -> io::Result<Self> {
        let root = self.local.with_file_name("profile");
        drop(self.profile);
        Ok(Self {
            profile: Profile::open(&root)?,
            ..self
        })
    }

    /// Let another thread do the long work, as the daemon does.
    pub fn fetch_apart(&mut self, request: &str, bytes: &'static [u8]) -> io::Result<Fetched> {
        let read = || Source::new(self.catalog.clone(), Default::default());
        let now = SystemTime::now();
        let started = self
            .profile
            .start_fetch(7, request, now, read, |_| Ok(()))?;
        let Started::Fetch(fetch) = started else {
            panic!("nothing to fetch");
        };
        let run = move || fetch.run(|| false, |_, _, stage| stage.write_all(bytes));
        Ok(std::thread::spawn(run).join().expect("a worker"))
    }

    /// Request the next version of the file.
    pub fn update(&mut self, bytes: &[u8]) -> io::Result<String> {
        self.catalog = listing(&[(2, "a", bytes)])?;
        assert_eq!(self.survey()?, [Next::Download(2)]);
        self.request(2)
    }

    /// Publish the first version of one file, restart, and request the next version.
    fn updated(old: &'static [u8], new: &'static [u8]) -> io::Result<(Self, String)> {
        Self::updated_in(false, old, new)
    }

    /// The same, with private storage on another volume than the profile.
    pub fn updated_in(
        apart: bool,
        old: &'static [u8],
        new: &'static [u8],
    ) -> io::Result<(Self, String)> {
        let mut pair = Self::new(&[(2, "a", old)])?;
        let request = pair.request(2)?;
        let fetched = pair.fetch(&request, old)?;
        assert!(matches!(pair.publish(fetched)?, Outcome::Committed(_)));
        pair.catalog = listing(&[(2, "a", new)])?;
        let mut pair = pair.reopen()?;
        assert_eq!(pair.survey()?, [Next::Download(2)]);
        OTHER_DEVICE.set(apart);
        let request = pair.request(2);
        OTHER_DEVICE.set(false);
        Ok((pair, request?))
    }
}

#[test]
fn only_workers_read_whole_files() -> io::Result<()> {
    let reads = || crate::folders::READS.get();
    for restart in [false, true] {
        let (mut pair, request) = Pair::updated(b"old bytes", b"new")?;
        let before = reads();
        let mut fetched = pair.fetch_apart(&request, b"new")?;
        if restart {
            let now = SystemTime::now();
            pair.profile.finish_fetch(fetched, now, |_| Ok(()))?;
            pair = pair.reopen()?;
            assert_eq!(pair.survey()?, [Next::Resume(request.clone())]);
            fetched = pair.fetch_apart(&request, b"more")?;
        }
        assert!(matches!(pair.publish(fetched)?, Outcome::Committed(_)));
        assert_eq!(reads(), before, "restart: {restart}");
        assert_eq!(std::fs::read(pair.local.join("a"))?, b"new");
        assert_eq!(pair.survey()?, []);
    }
    Ok(())
}

/// A daemon first drops orphans, then surveys. Neither may read a film on the main loop.
#[test]
fn after_a_crash_only_workers_read_the_files_of_an_interrupted_update() -> io::Result<()> {
    let reads = || crate::folders::READS.get();
    for (replaces, step) in [
        (false, Boundary::Ambiguous),
        (false, Boundary::Installed),
        (true, Boundary::Ambiguous),
        (true, Boundary::Backup),
        (true, Boundary::Installed),
    ] {
        let (mut pair, request) = Pair::interrupted(replaces, step)?;
        let before = reads();
        pair.profile.drop_orphans(7)?;
        let survey = pair.survey_once()?;
        assert!(survey.undoing);
        assert_eq!(survey.next, [Next::Resume(request.clone())], "{step:?}");
        let fetched = pair.fetch_apart(&request, b"unused")?;
        let survey = pair.survey_once()?;
        assert!(survey.undoing && survey.removed.is_none());
        assert!(survey.next.is_empty(), "{step:?}");
        let outcome = pair.publish(fetched)?;
        let arrived = step == Boundary::Installed;
        assert_eq!(matches!(outcome, Outcome::Recovered(_)), arrived);
        assert_eq!(matches!(outcome, Outcome::Committed(_)), !arrived);
        assert_eq!(reads(), before, "{replaces} {step:?}");
        assert_eq!(std::fs::read(pair.local.join("a"))?, b"new");
        assert_eq!(pair.survey()?, [], "{step:?}");
    }
    Ok(())
}

#[test]
fn settings_recovery_never_reads_on_the_owner() -> io::Result<()> {
    for change in ["pause", "apply", "filter"] {
        let (mut pair, _) = Pair::interrupted(true, Boundary::Installed)?;
        let (revision, limit) = pair.profile.current()?;
        let config = pair.private("config.toml");
        let before = crate::folders::READS.get();
        let result = match change {
            "pause" => pair.profile.pause(&pair.catalog, revision, "films", true),
            "apply" => {
                let config = format!("download_limit_kib = {limit}\n");
                let token = pair
                    .profile
                    .preview(&pair.catalog, revision, config)?
                    .token
                    .clone();
                pair.profile.apply(&pair.catalog, &token, |_| Ok(()))
            }
            _ => {
                let text = std::fs::read_to_string(&config)?;
                std::fs::write(&config, format!("{text}exclude = ['a']\n"))?;
                pair.profile.refresh()
            }
        };
        assert_eq!(crate::folders::READS.get(), before, "{change}");
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert_eq!(pair.profile.current()?.0, revision);
    }
    Ok(())
}

#[test]
fn settings_report_an_open_failure_from_the_worker() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let (mut pair, request) = Pair::interrupted(true, Boundary::Installed)?;
    let before = pair.profile.current()?;
    let backup = pair.private(&format!("{request}.previous"));
    std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o000))?;
    let result = pair.profile.pause(&pair.catalog, before.0, "films", true);
    let read = result.unwrap_err().downcast::<super::SettingsRead>()?;
    let error = pair.check(read).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(pair.profile.current()?, before);
    assert!(pair.profile.operation(7, &request)?.claimed());
    std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o600))?;
    pair.pause_for_update()?;
    assert_eq!(std::fs::read(backup)?, b"old");
    Ok(())
}

#[test]
fn settings_pause_keeps_a_pending_limit_but_rejects_a_stale_revision() -> io::Result<()> {
    let (mut pair, _) = Pair::interrupted(true, Boundary::Installed)?;
    let (revision, limit) = pair.profile.current()?;
    let config = pair.private("config.toml");
    let edited = format!("download_limit_kib = {}\n{}", limit + 1, pair.films());
    std::fs::write(&config, &edited)?;
    pair.pause_for_update()?;
    assert_eq!(pair.profile.current()?, (revision + 2, limit + 1));
    assert_eq!(std::fs::read_to_string(config)?, edited);
    let stale = pair.profile.pause(&pair.catalog, revision, "films", false);
    assert_eq!(stale.unwrap_err().to_string(), crate::limit::STALE);
    assert!(pair.profile.download_pairs(7)?.is_empty());
    Ok(())
}

#[test]
fn settings_recheck_the_preview_and_files_after_a_worker_returns() -> io::Result<()> {
    let (mut pair, request) = Pair::interrupted(true, Boundary::Installed)?;
    let (revision, limit) = pair.profile.current()?;
    let config = format!("download_limit_kib = {limit}\n");
    let token = pair
        .profile
        .preview(&pair.catalog, revision, config)?
        .token
        .clone();
    let result = pair.profile.apply(&pair.catalog, &token, |_| Ok(()));
    let read = result.unwrap_err().downcast::<super::SettingsRead>()?;
    let backup = pair.private(&format!("{request}.previous"));
    let moved = pair.local.join("original");
    std::fs::rename(&backup, &moved)?;
    std::fs::write(&backup, b"mine")?;
    let config = pair.private("config.toml");
    let text = std::fs::read_to_string(&config)?;
    let edit = format!("{text}exclude = ['a']\n");
    std::fs::write(&config, &edit)?;
    assert!(
        pair.check(read).is_err(),
        "the backup was replaced before open"
    );
    assert!(pair.apply(&token).is_err());
    assert_eq!(pair.profile.current()?.0, revision);
    assert_eq!(std::fs::read_to_string(&config)?, edit);
    assert_eq!(std::fs::read(&backup)?, b"mine");
    let error = pair.profile.refresh().unwrap_err();
    let read = pair.profile.pending_edit().ok_or(error)?;
    assert!(pair.profile.unused().is_some());
    let latest = format!("{text}exclude = ['b']\n");
    std::fs::write(&config, &latest)?;
    pair.check(read)?;
    pair.refresh_after_reads()?;
    assert_eq!(pair.profile.active, latest);
    assert_eq!(std::fs::read(pair.local.join("a"))?, b"mine");
    assert_eq!(std::fs::read(moved)?, b"old");
    Ok(())
}

/// The worker can wait for put.io, but the user's own file cannot.
#[test]
fn an_old_file_returns_before_any_worker_or_listing() -> io::Result<()> {
    let (mut pair, request) = Pair::interrupted(true, Boundary::Backup)?;
    let (file, reads) = (pair.local.join("a"), crate::folders::READS.get());
    assert!(!file.try_exists()?);
    pair.profile.drop_orphans(7)?;
    assert_eq!(std::fs::read(&file)?, b"old");
    assert_eq!(crate::folders::READS.get(), reads);
    assert!(pair.profile.operation(7, &request)?.claimed());
    let pair = &mut pair.reopen()?;
    let fetched = pair.fetch_apart(&request, b"unused")?;
    assert!(matches!(pair.publish(fetched)?, Outcome::Committed(_)));
    assert_eq!(std::fs::read(&file)?, b"new");
    Ok(())
}

/// The start finds the folder away, so only a later survey can return the file.
#[test]
fn an_old_file_returns_with_its_folder_before_any_worker() -> io::Result<()> {
    let (mut pair, request) = Pair::interrupted(true, Boundary::Backup)?;
    let away = pair.local.with_file_name("away");
    std::fs::rename(&pair.local, &away)?;
    pair.profile.drop_orphans(7)?;
    assert!(!away.join("a").try_exists()?);
    std::fs::rename(&away, &pair.local)?;
    let survey = pair.survey_once()?;
    assert_eq!(survey.next, [Next::Resume(request)]);
    assert_eq!(std::fs::read(pair.local.join("a"))?, b"old");
    Ok(())
}

#[test]
fn an_undo_never_runs_after_stop() -> io::Result<()> {
    let (mut pair, request) = Pair::interrupted(true, Boundary::Backup)?;
    let fetched = pair.fetch_apart(&request, b"unused")?;
    pair.profile.stop(true)?;
    let now = SystemTime::now();
    assert!(pair.profile.finish_fetch(fetched, now, |_| Ok(())).is_err());
    let read = || Source::new(pair.catalog.clone(), Default::default());
    let started = pair.profile.start_fetch(7, &request, now, read, |_| Ok(()));
    assert!(started.is_err());
    assert!(!pair.local.join("a").try_exists()?);
    pair.profile.stop(false)?;
    assert_eq!(pair.survey()?, [Next::Resume(request)]);
    assert_eq!(std::fs::read(pair.local.join("a"))?, b"old");
    Ok(())
}

#[test]
fn a_file_in_its_place_is_never_recorded_after_stop() -> io::Result<()> {
    for replaces in [false, true] {
        let (mut pair, request) = Pair::interrupted(replaces, Boundary::Installed)?;
        let fetched = pair.fetch_apart(&request, b"unused")?;
        pair.profile.stop(true)?;
        let now = SystemTime::now();
        assert!(pair.profile.finish_fetch(fetched, now, |_| Ok(())).is_err());
        let read = || Source::new(pair.catalog.clone(), Default::default());
        let started = pair.profile.start_fetch(7, &request, now, read, |_| Ok(()));
        assert!(started.is_err());
        assert!(pair.profile.operation(7, &request)?.claimed());
        assert_eq!(std::fs::read(pair.local.join("a"))?, b"new");
        pair.profile.stop(false)?;
        assert_eq!(pair.survey()?, []);
        let outcome = pair.profile.operation(7, &request)?.outcome;
        assert!(matches!(outcome, Outcome::Recovered(_)), "{outcome:?}");
        assert_eq!(std::fs::read(pair.local.join("a"))?, b"new");
    }
    Ok(())
}

/// The new file is still in private storage, so nothing at its name can hold back the undo.
#[test]
fn an_odd_item_at_the_name_never_blocks_an_undo_before_the_move() -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    for (replaces, item) in [
        (false, "folder"),
        (false, "symlink"),
        (false, "unreadable"),
        (true, "folder"),
        (true, "symlink"),
        (true, "unreadable"),
        (true, "hard link"),
    ] {
        let case = format!("{replaces} {item}");
        let (mut pair, request) = Pair::interrupted(replaces, Boundary::Ambiguous)?;
        let (file, other) = (pair.local.join("a"), pair.local.with_file_name("other"));
        if item != "hard link" {
            let _ = std::fs::remove_file(&file);
        }
        match item {
            "folder" => std::fs::create_dir(&file)?,
            "symlink" => {
                std::fs::write(&other, b"mine")?;
                symlink(&other, &file)?;
            }
            "unreadable" => {
                std::fs::write(&file, b"mine")?;
                std::fs::set_permissions(&file, PermissionsExt::from_mode(0o000))?;
            }
            _ => std::fs::hard_link(&file, &other)?,
        }
        let inode = || std::fs::symlink_metadata(&file).map(|found| found.ino());
        let before = inode()?;
        for _ in 0..2 {
            assert_eq!(pair.stuck()?, [""; 0], "{case}");
            assert!(!pair.profile.operation(7, &request)?.claimed(), "{case}");
            pair = pair.reopen()?;
        }
        assert_eq!(inode()?, before, "{case}");
    }
    Ok(())
}

/// No download-only survey would ever undo this one.
#[test]
fn an_undo_that_failed_before_a_change_to_two_way_still_ends() -> io::Result<()> {
    let (mut pair, request) = Pair::interrupted(true, Boundary::Backup)?;
    let (stage, link) = (
        pair.private(&format!("{request}.stage")),
        pair.private("link"),
    );
    std::fs::hard_link(stage, &link)?;
    let films = pair.films().replace("'download'", "'two-way'");
    pair.configure(&films)?;
    std::fs::remove_file(link)?;
    let mut pair = pair.reopen()?;
    assert!(pair.profile.operation(7, &request)?.claimed());
    pair.change(|pair| pair.profile.drop_orphans(7))?;
    assert!(!pair.profile.operation(7, &request)?.claimed());
    assert_eq!(std::fs::read(pair.local.join("a"))?, b"old");
    Ok(())
}

/// The other files are still read by a worker, and the reason is reported.
#[test]
fn a_file_that_cannot_be_opened_keeps_the_reads_of_an_undo_in_the_worker() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let reads = || crate::folders::READS.get();
    let (mut pair, request) = Pair::interrupted(true, Boundary::Installed)?;
    let file = pair.local.join("a");
    let access = |mode| std::fs::set_permissions(&file, PermissionsExt::from_mode(mode));
    access(0o000)?;
    let before = reads();
    pair.profile.drop_orphans(7)?;
    assert_eq!(pair.survey_once()?.next, [Next::Resume(request)]);
    let stuck = pair.stuck()?;
    assert!(stuck[0].contains("Permission denied") && stuck.len() == 1);
    assert_eq!(reads(), before);
    access(0o600)?;
    assert_eq!(pair.stuck()?, [""; 0]);
    assert_eq!(std::fs::read(&file)?, b"new");
    Ok(())
}

#[test]
fn an_edit_during_an_update_is_never_replaced() -> io::Result<()> {
    for late in [false, true] {
        let (mut pair, request) = Pair::updated(b"old", b"new")?;
        let file = pair.local.join("a");
        if late {
            let fetched = pair.fetch_apart(&request, b"new")?;
            std::fs::write(&file, b"mine")?;
            assert!(pair.publish(fetched).is_err());
        } else {
            std::fs::write(&file, b"mine")?;
            assert!(pair.fetch_apart(&request, b"new").is_err());
        }
        assert_eq!(std::fs::read(&file)?, b"mine");
    }
    Ok(())
}

/// A program that maps a file into memory can change its bytes before its times change.
#[test]
fn the_worker_finds_an_edit_that_kept_the_file_times() -> io::Result<()> {
    use crate::folders::Reading;
    let (pair, _) = Pair::updated(b"old", b"new")?;
    let file = pair.local.join("a");
    std::fs::write(&file, b"own")?;
    let hidden = Reading::of(&mut std::fs::File::open(&file)?, || false)?.expect("a reading");
    let scopes = pair.profile.bindings.scopes()?;
    pair.profile
        .journal
        .digests()
        .save(&[crate::profile::reads::Digest {
            scope: scopes.into_iter().next().expect("a folder"),
            inode: hidden.receipt().identity,
            stamp: hidden.stamp,
            content: crate::planner::Verified::of(b"old"),
        }])?;
    let mut pair = pair.reopen()?;
    let Some(Next::Resume(request)) = pair.survey()?.pop() else {
        panic!("no request");
    };
    let fetched = pair.fetch_apart(&request, b"new")?;
    assert!(pair.publish(fetched).is_err());
    assert_eq!(std::fs::read(&file)?, b"own");
    Ok(())
}

#[test]
fn a_file_touched_after_the_worker_read_it_never_blocks_its_update() -> io::Result<()> {
    for edited in [false, true] {
        let (mut pair, request) = Pair::updated(b"old", b"new")?;
        let file = pair.local.join("a");
        let fetched = pair.fetch_apart(&request, b"new")?;
        let touch = || {
            let file = std::fs::File::options().write(true).open(&file)?;
            file.set_modified(SystemTime::now() - std::time::Duration::from_secs(60))
        };
        touch()?;
        assert!(pair.publish(fetched).is_err());
        pair.survey()?;
        pair.profile.reads.wait_idle();
        let read = || Source::new(pair.catalog.clone(), Default::default());
        let now = SystemTime::now();
        for goal in [Goal::Verify, Goal::Commit] {
            let result = pair
                .profile
                .advance(7, &request, goal, now, read, |_| Ok(()));
            assert_eq!(result.is_err(), goal == Goal::Commit);
        }
        let outcome = pair.profile.operation(7, &request)?.outcome;
        assert!(matches!(outcome, Outcome::Verified(_)), "{outcome:?}");
        if edited {
            std::fs::write(&file, b"mine")?;
            pair.survey()?;
            pair.profile.reads.wait_idle();
            assert_eq!(pair.survey()?, []);
            let outcome = pair.profile.operation(7, &request)?.outcome;
            assert_eq!(outcome, Outcome::Dropped);
            assert_eq!(std::fs::read(&file)?, b"mine");
        } else {
            assert_eq!(pair.survey()?, [Next::Resume(request.clone())]);
            let fetched = pair.fetch_apart(&request, b"unused")?;
            assert!(matches!(pair.publish(fetched)?, Outcome::Committed(_)));
            assert_eq!(std::fs::read(&file)?, b"new");
        }
    }
    Ok(())
}

impl Pair {
    /// Restart after a crash at this step of an update, or of a first download.
    pub fn interrupted(replaces: bool, step: Boundary) -> io::Result<(Self, String)> {
        let (mut pair, request) = if replaces {
            Pair::updated(b"old", b"new")?
        } else {
            let mut pair = Pair::new(&[(2, "a", b"new")])?;
            let request = pair.request(2)?;
            (pair, request)
        };
        pair = pair.interrupt(&request, step)?;
        Ok((pair, request))
    }

    fn interrupt(mut self, request: &str, step: Boundary) -> io::Result<Self> {
        let pair = &mut self;
        let fetched = pair.fetch_apart(request, b"new")?;
        let now = SystemTime::now();
        pair.profile.finish_fetch(fetched, now, |_| Ok(()))?;
        let read = || Source::new(pair.catalog.clone(), Default::default());
        let profile = &mut pair.profile;
        profile.advance(7, request, Goal::Verify, now, read, |_| Ok(()))?;
        let stop = |at| match at == step {
            true => Err(io::Error::other("interrupted")),
            false => Ok(()),
        };
        let result = profile.advance(7, request, Goal::Commit, now, read, stop);
        assert!(result.is_err());
        let pair = self.reopen()?;
        assert!(pair.profile.operation(7, request)?.claimed());
        Ok(pair)
    }

    pub fn private(&self, name: &str) -> PathBuf {
        self.local.with_file_name("profile").join(name)
    }

    fn stuck(&mut self) -> io::Result<Vec<String>> {
        let survey = self.survey_apart()?;
        let stuck = survey.stuck.into_iter();
        Ok(stuck.map(|(_, error)| error.to_string()).collect())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Then {
    Nothing,
    NewVersion,
    Gone,
    TwoWay,
    Unpaired,
    PausedFirst,
    ConfigEdited,
    Edited,
    Replaced,
    Deleted,
    MovedAway,
}

impl Pair {
    /// Sync ended the request itself, so its file is not one that the user deleted or cancelled.
    fn lists_no_deleted_file(&mut self, case: &str) -> io::Result<()> {
        let plan = self.profile.plan_pages(&self.catalog, "films".into())?;
        assert_eq!(plan.items.len(), plan.changes, "{case}");
        Ok(())
    }
}

fn interrupt(replaces: bool, step: Boundary, then: Then) -> io::Result<()> {
    use Then::{
        ConfigEdited, Deleted, Edited, Gone, MovedAway, NewVersion, Nothing, PausedFirst, Replaced,
        TwoWay, Unpaired,
    };
    let case = format!("{replaces} {step:?} {then:?}");
    let (mut pair, request) = Pair::interrupted(replaces, step)?;
    let (file, away) = (pair.local.join("a"), pair.local.with_file_name("away"));
    let before = std::fs::read(&file).ok();
    match then {
        Nothing => (),
        Unpaired => {
            pair.profile.stop(true)?;
            pair.configure("")?;
            pair.profile.stop(false)?;
        }
        PausedFirst => {
            pair.pause_for_update()?;
            pair.configure("")?;
        }
        ConfigEdited => {
            std::fs::write(pair.private("config.toml"), "download_limit_kib = 100\n")?;
            pair.configure("")?;
        }
        NewVersion => pair.catalog = listing(&[(2, "a", b"newest")])?,
        Gone => pair.catalog = listing(&[])?,
        Edited => std::fs::write(&file, b"mine")?,
        Replaced => {
            std::fs::write(&away, b"mine")?;
            std::fs::rename(&away, &file)?;
        }
        Deleted => drop(std::fs::remove_file(&file)),
        MovedAway => drop(std::fs::rename(&file, &away)),
        TwoWay => {
            let films = format!(
                "[folders.7.pairs.films]\nlocal = {:?}\nremote = 0\nmode = 'two-way'\n",
                pair.local
            );
            pair.configure(&films)?;
        }
    }
    let old = replaces.then(|| b"old".to_vec());
    pair.profile.drop_orphans(7)?;
    if pair.profile.operation(7, &request)?.claimed() {
        pair.survey_apart()?;
    }
    assert!(!pair.profile.operation(7, &request)?.claimed(), "{case}");
    let found = std::fs::read(&file).ok();
    if matches!(then, TwoWay | Unpaired | PausedFirst | ConfigEdited) {
        let arrived = step == Boundary::Installed;
        let kept = if arrived { Some(b"new".to_vec()) } else { old };
        assert_eq!(found, kept, "{case}");
        let outcome = pair.profile.operation(7, &request)?.outcome;
        let recorded = matches!(outcome, Outcome::Recovered(_));
        assert!(
            recorded == arrived && (arrived || outcome == Outcome::Dropped),
            "{case}"
        );
        pair.catalog = listing(&[(2, "a", b"newest")])?;
        let films = pair.films();
        pair.configure(&films)?;
        pair.lists_no_deleted_file(&case)?;
        for _ in 0..3 {
            for next in pair.survey()? {
                let request = match next {
                    Next::Download(id) => pair.request(id)?,
                    Next::Resume(request) => request,
                };
                pair.complete(&request, b"newest")?;
            }
            pair.profile.reads.wait_idle();
        }
        assert_eq!(std::fs::read(&file)?, b"newest", "{case}");
        return Ok(());
    }
    let arrived = step == Boundary::Installed;
    let mut wanted = if arrived { Some(b"new".to_vec()) } else { old };
    if matches!(then, Edited | Replaced) {
        wanted = Some(b"mine".to_vec());
    }
    if matches!(then, Deleted | MovedAway) {
        wanted = found.clone();
    }
    assert_eq!(found, wanted, "{case}");
    pair.lists_no_deleted_file(&case)?;
    for _ in 0..3 {
        let next = pair.survey()?;
        pair.profile.reads.wait_idle();
        let bytes: &[u8] = match then {
            NewVersion => b"newest",
            _ => b"new",
        };
        let Some(next) = next.first() else {
            continue;
        };
        let request = match next {
            Next::Download(id) => pair.request(*id)?,
            Next::Resume(request) => request.clone(),
        };
        let outcome = pair.complete(&request, bytes)?;
        assert!(
            matches!(outcome, Outcome::Committed(_)),
            "{case}: {outcome:?}"
        );
        wanted = Some(bytes.to_vec());
    }
    assert_eq!(std::fs::read(&file).ok(), wanted, "{case}");
    let expected: Option<&[u8]> = match then {
        Nothing | Deleted | MovedAway => Some(b"new"),
        NewVersion => Some(b"newest"),
        Edited | Replaced => Some(b"mine"),
        _ if arrived => Some(b"new"),
        _ => replaces.then_some(b"old"),
    };
    assert_eq!(wanted.as_deref(), expected, "{case}");
    if then == MovedAway {
        assert_eq!(std::fs::read(&away).ok(), before, "{case}");
    }
    assert_eq!(pair.survey()?, [], "{case}");
    Ok(())
}

/// Whatever happens after an update was interrupted, the folder holds a whole file under its
/// name, and nothing waits for the user.
#[test]
fn an_interrupted_update_never_hides_a_file_or_blocks_the_next_one() {
    use Then::{
        ConfigEdited, Deleted, Edited, Gone, MovedAway, NewVersion, Nothing, PausedFirst, Replaced,
        TwoWay, Unpaired,
    };
    let steps = [
        (false, Boundary::Ambiguous),
        (false, Boundary::Installed),
        (true, Boundary::Ambiguous),
        (true, Boundary::Backup),
        (true, Boundary::Installed),
    ];
    std::thread::scope(|scope| {
        for (replaces, step) in steps {
            scope.spawn(move || {
                for then in [
                    Nothing,
                    NewVersion,
                    Gone,
                    TwoWay,
                    Unpaired,
                    PausedFirst,
                    ConfigEdited,
                    Edited,
                    Replaced,
                    Deleted,
                    MovedAway,
                ] {
                    interrupt(replaces, step, then).expect("an undone update");
                }
            });
        }
    });
}

/// Another program holds the journal, so the record fails until the next start.
#[test]
fn a_file_in_its_place_stays_there_until_it_is_recorded() -> io::Result<()> {
    for replaces in [false, true] {
        let (mut pair, request) = Pair::interrupted(replaces, Boundary::Installed)?;
        let file = pair.local.join("a");
        for _ in 0..2 {
            let fetched = pair.fetch_apart(&request, b"unused")?;
            let journal = rusqlite::Connection::open(pair.private("runtime.sqlite"));
            let journal = journal.expect("the journal");
            journal.execute_batch("BEGIN IMMEDIATE").expect("a lock");
            let now = SystemTime::now();
            assert!(pair.profile.finish_fetch(fetched, now, |_| Ok(())).is_err());
            assert_eq!(std::fs::read(&file)?, b"new");
            drop(journal);
            pair = pair.reopen()?;
            assert!(pair.profile.operation(7, &request)?.claimed());
        }
        let fetched = pair.fetch_apart(&request, b"unused")?;
        let now = SystemTime::now();
        let outcome = pair.profile.finish_fetch(fetched, now, |_| Ok(()))?.outcome;
        assert!(matches!(outcome, Outcome::Recovered(_)), "{outcome:?}");
        assert_eq!(std::fs::read(&file)?, b"new");
        // The recovery saved what it read, so no later scan reads the file again.
        let mut pair = pair.reopen()?;
        assert_eq!(pair.survey()?, []);
        pair.profile.reads.wait_idle();
        assert_eq!(pair.profile.reads.attempts(), 0, "{replaces}");
    }
    Ok(())
}

/// The edit has no name in the folder, so only the list of problems shows it.
#[test]
fn an_edited_old_version_stays_named_until_the_user_moves_it() -> io::Result<()> {
    let (mut pair, request) = Pair::interrupted(true, Boundary::Installed)?;
    let (file, backup) = (pair.local.join("a"), format!("{request}.previous"));
    let mut program = std::fs::File::options().append(true).open(&file)?;
    std::fs::write(pair.private(&backup), b"own")?;
    for bytes in [&b"new"[..], b"new", b"newest"] {
        pair.catalog = listing(&[(2, "a", bytes)])?;
        for _ in 0..2 {
            let stuck = pair.stuck()?;
            assert!(stuck.len() == 1 && stuck[0].contains(&backup), "{stuck:?}");
        }
        assert_eq!(std::fs::read(&file)?, b"new");
        pair = pair.reopen()?;
    }
    program.write_all(b" and an edit")?;
    assert!(pair.stuck()?[0].contains(&backup));
    std::fs::rename(pair.private(&backup), pair.local.join("saved"))?;
    assert_eq!(pair.stuck()?, [""; 0]);
    pair.profile.reads.wait_idle();
    assert_eq!(pair.survey()?, []);
    assert_eq!(std::fs::read(pair.local.join("saved"))?, b"own");
    assert_eq!(std::fs::read(&file)?, b"new and an edit");
    Ok(())
}

/// A program that still has a file open can change it after Sync moved it.
#[test]
fn an_edit_in_private_storage_is_returned_or_reported() -> io::Result<()> {
    for step in [Boundary::Backup, Boundary::Installed] {
        for occupied in [false, true] {
            let (mut pair, request) = Pair::interrupted(true, step)?;
            let (file, backup) = (pair.local.join("a"), format!("{request}.previous"));
            std::fs::write(pair.private(&backup), b"mine")?;
            let arrived = step == Boundary::Installed && !occupied;
            if occupied {
                std::fs::write(&file, b"other")?;
            }
            if occupied || arrived {
                let stuck = pair.stuck()?;
                assert!(stuck[0].contains(&backup), "{stuck:?}");
                std::fs::rename(pair.private(&backup), pair.local.join("saved"))?;
            }
            assert_eq!(pair.stuck()?, [""; 0]);
            let moved = occupied || arrived;
            let kept = if moved { "saved" } else { "a" };
            assert_eq!(std::fs::read(pair.local.join(kept))?, b"mine", "{step:?}");
            let bytes: &[u8] = match (occupied, arrived) {
                (true, _) => b"other",
                (_, true) => b"new",
                _ => b"mine",
            };
            assert_eq!(std::fs::read(&file)?, bytes);
            let outcome = pair.profile.operation(7, &request)?.outcome;
            assert_eq!(matches!(outcome, Outcome::Recovered(_)), arrived);
        }
    }
    let (mut pair, request) = Pair::interrupted(true, Boundary::Backup)?;
    let stage = format!("{request}.stage");
    std::fs::write(pair.private(&stage), b"mine")?;
    for _ in 0..2 {
        let stuck = pair.stuck()?;
        assert!(stuck[0].contains(&stage), "{stuck:?}");
        assert_eq!(std::fs::read(pair.private(&stage))?, b"mine");
    }
    std::fs::rename(pair.private(&stage), pair.local.join("saved"))?;
    assert_eq!(pair.stuck()?, [""; 0]);
    assert_eq!(std::fs::read(pair.local.join("a"))?, b"old");
    pair.profile.reads.wait_idle();
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    Ok(())
}

impl Pair {
    fn refresh_after_reads(&mut self) -> io::Result<()> {
        for _ in 0..8 {
            let Err(error) = self.profile.refresh() else {
                return Ok(());
            };
            let read = self.profile.pending_edit().ok_or(error)?;
            self.check(read)?;
        }
        panic!("filter edit never settled")
    }
}

#[test]
fn a_new_pattern_returns_the_old_file_of_an_interrupted_update() -> io::Result<()> {
    let (mut pair, _) = Pair::interrupted(true, Boundary::Backup)?;
    let file = pair.local.join("a");
    assert!(!file.exists());
    let config = pair.private("config.toml");
    let text = std::fs::read_to_string(&config)?;
    std::fs::write(&config, format!("{text}exclude = ['a']\n"))?;
    assert_eq!(
        pair.profile.refresh().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(std::fs::read(&file)?, b"old");
    pair.refresh_after_reads()?;
    assert_eq!(std::fs::read(&file)?, b"old");
    assert!(pair.survey()?.is_empty());
    assert_eq!(std::fs::read(&file)?, b"old");
    Ok(())
}

/// Let this folder not open while the returned file exists.
fn hold(folder: &std::path::Path) -> io::Result<std::path::PathBuf> {
    crate::folders::before_open(|folder| {
        while folder.with_extension("held").exists() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
    let held = folder.with_extension("held");
    std::fs::write(&held, "")?;
    Ok(held)
}

#[test]
fn an_edit_in_private_storage_is_not_forgotten_while_its_folder_waits() -> io::Result<()> {
    let (mut pair, request) = Pair::interrupted(true, Boundary::Installed)?;
    let backup = pair.private(&format!("{request}.previous"));
    std::fs::write(&backup, b"mine")?;
    let held = hold(&pair.local)?;
    let token = pair.profile.remove(None, "films")?.0.token.clone();
    let error = pair.profile.apply_removal(&token, |_| Ok(())).unwrap_err();
    assert!(crate::folders::is_waiting(&error), "{error}");
    assert_eq!(std::fs::read(&backup)?, b"mine");
    assert!(pair.profile.operation(7, &request)?.claimed());
    std::fs::remove_file(held)?;
    while let Err(error) = pair.configure("") {
        assert!(crate::folders::is_waiting(&error), "{error}");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(std::fs::read(pair.local.join("a"))?, b"mine");
    Ok(())
}

#[test]
fn an_edit_in_private_storage_returns_before_its_pair_is_removed() -> io::Result<()> {
    for pause in [false, true] {
        let (mut pair, request) = Pair::interrupted(true, Boundary::Installed)?;
        std::fs::write(pair.private(&format!("{request}.previous")), b"mine")?;
        if pause {
            pair.pause_for_update()?;
        }
        pair.configure("")?;
        assert_eq!(std::fs::read(pair.local.join("a"))?, b"mine");
    }
    Ok(())
}

#[test]
fn a_new_version_returns_a_file_that_was_deleted_before_it() -> io::Result<()> {
    for (name, bytes, returns) in [
        ("a", &b"old"[..], false),
        ("b", b"old", false),
        ("a", b"new", true),
        ("b", b"new", true),
    ] {
        let (mut pair, _) = Pair::updated(b"old", b"new")?;
        pair.catalog = listing(&[(2, name, bytes)])?;
        std::fs::remove_file(pair.local.join("a"))?;
        pair.survey()?;
        let mut pair = pair.reopen()?;
        let next = pair.survey()?;
        assert_eq!(next.len(), usize::from(returns), "{name} {next:?}");
        if returns {
            let request = pair.request(2)?;
            let outcome = pair.complete(&request, bytes)?;
            assert!(matches!(outcome, Outcome::Committed(_)));
            assert_eq!(std::fs::read(pair.local.join(name))?, bytes);
        }
        assert_eq!(pair.survey()?, []);
        assert_eq!(pair.profile.plan(&pair.catalog, "films")?, []);
    }
    Ok(())
}

#[test]
fn a_cancelled_version_stays_cancelled_after_the_old_file_is_deleted() -> io::Result<()> {
    let (mut pair, request) = Pair::updated(b"old", b"new")?;
    let source = pair.source()?;
    let profile = &mut pair.profile;
    profile.cancel(7, &request, || Ok(source), |_| Ok(()))?;
    std::fs::remove_file(pair.local.join("a"))?;
    for _ in 0..2 {
        assert_eq!(pair.survey()?, []);
    }
    pair.catalog = listing(&[(2, "a", b"newest")])?;
    pair.survey()?;
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    Ok(())
}

/// Collects the outcomes met while comparing reserved space in memory and in the database.
#[derive(Default)]
struct Audit(std::collections::BTreeSet<&'static str>);

impl Audit {
    fn check(&mut self, pair: &Pair) -> io::Result<u64> {
        let (reserved, outcomes) = pair.profile.journal.audit()?;
        self.0.extend(outcomes.iter().map(|outcome| match outcome {
            Outcome::Intent => "intent",
            Outcome::Allocated(_) => "allocated",
            Outcome::Staged(_) => "staged",
            Outcome::Verified(_) => "verified",
            Outcome::Ambiguous(_) => "ambiguous",
            Outcome::RollingBack(_) => "rolling back",
            Outcome::RolledBack => "rolled back",
            Outcome::Committed(_) => "committed",
            Outcome::Recovered(_) => "recovered",
            Outcome::Removed(_) => "removed",
            Outcome::Cancelled => "cancelled",
            Outcome::Dropped => "dropped",
            Outcome::CleanupPending { .. } => "cleanup pending",
        }));
        Ok(reserved)
    }

    /// Compare before and after a restart.
    fn restart(&mut self, pair: Pair) -> io::Result<Pair> {
        let before = self.check(&pair)?;
        let pair = pair.reopen()?;
        assert_eq!(self.check(&pair)?, before);
        Ok(pair)
    }
}

fn fail_at(step: Boundary) -> impl Fn(Boundary) -> io::Result<()> + Copy {
    move |at| match at == step {
        true => Err(io::Error::other("interrupted")),
        false => Ok(()),
    }
}

impl Pair {
    /// Download one file and fail at this step.
    fn download_until(&mut self, id: u64, step: Boundary, audit: &mut Audit) -> io::Result<()> {
        let (source, now) = (self.source()?, SystemTime::now());
        let read = || Ok(source.clone());
        let stop = fail_at(step);
        let request = self.profile.request_download(&source, "films", id, stop)?;
        let request = request.expect("a request");
        audit.check(self)?;
        let started = self.profile.start_fetch(7, &request, now, read, stop)?;
        audit.check(self)?;
        let Started::Fetch(fetch) = started else {
            panic!("nothing to fetch");
        };
        let fetched = fetch.run(|| false, |_, _, stage| stage.write_all(b"new"));
        self.profile.finish_fetch(fetched, now, stop)?;
        audit.check(self)?;
        for goal in [Goal::Verify, Goal::Commit] {
            self.profile.advance(7, &request, goal, now, read, stop)?;
            audit.check(self)?;
        }
        Ok(())
    }
}

/// The free-space check counts only pending requests, so a request that reserves space must
/// never be missing from them.
#[test]
fn every_request_that_reserves_space_is_pending() -> io::Result<()> {
    let mut audit = Audit::default();
    for (replaces, only) in [
        (false, &[Boundary::Publishing][..]),
        (true, &[Boundary::BeforeBackup, Boundary::Backup]),
    ] {
        let steps = [
            Boundary::Intent,
            Boundary::Created,
            Boundary::Allocated,
            Boundary::StageWritten,
            Boundary::Staged,
            Boundary::Verified,
            Boundary::Ambiguous,
            Boundary::BeforeInstall,
            Boundary::Installed,
            Boundary::Recording,
            Boundary::Committed,
        ];
        for &step in steps.iter().chain(only) {
            let mut pair = Pair::new(&[(2, "a", b"old"), (3, "b", b"waiting")])?;
            if replaces {
                let request = pair.request(2)?;
                pair.complete(&request, b"old")?;
            }
            pair.catalog = listing(&[(2, "a", b"new"), (3, "b", b"waiting")])?;
            pair.request(3)?;
            assert_eq!(audit.check(&pair)?, 7);
            let failed = pair.download_until(2, step, &mut audit);
            assert!(failed.is_err(), "{replaces} {step:?}");
            pair = audit.restart(pair)?;
            for _ in 0..3 {
                for next in pair.survey()? {
                    audit.check(&pair)?;
                    let request = match next {
                        Next::Download(id) => pair.request(id)?,
                        Next::Resume(request) => request,
                    };
                    let file = pair.profile.operation(7, &request)?.mapping.id;
                    let bytes: &[u8] = if file == 3 { b"waiting" } else { b"new" };
                    pair.complete(&request, bytes)?;
                    audit.check(&pair)?;
                }
                pair.profile.reads.wait_idle();
            }
            assert_eq!(audit.check(&pair)?, 0, "{replaces} {step:?}");
            assert_eq!(std::fs::read(pair.local.join("a"))?, b"new");
        }
    }

    let mut pair = Pair::new(&FILES)?;
    let request = pair.request(2)?;
    pair.request(4)?;
    let now = SystemTime::now();
    for _ in 0..3 {
        let at = pair.profile.operation(7, &request)?.retry;
        let at = at.map_or(now, |retry| retry.after);
        let source = pair.source()?;
        let read = || Ok(source.clone());
        let started = pair
            .profile
            .start_fetch(7, &request, at, read, |_| Ok(()))?;
        let Started::Fetch(fetch) = started else {
            panic!("nothing to fetch");
        };
        let cut = |_: &Operation, _, _: &mut Stage<'_>| {
            Err(Retry::stream_error(io::ErrorKind::TimedOut.into()))
        };
        let fetched = fetch.run(|| false, cut);
        assert!(pair.profile.finish_fetch(fetched, at, |_| Ok(())).is_err());
        assert_eq!(audit.check(&pair)?, 8);
        pair = audit.restart(pair)?;
    }
    pair.profile.retry_downloads(7, "films")?;
    assert_eq!(audit.check(&pair)?, 8);
    pair.catalog = listing(&[(2, "a", b"newer"), FILES[1], FILES[2]])?;
    pair.survey()?;
    assert_eq!(audit.check(&pair)?, 5);
    pair = audit.restart(pair)?;
    pair.configure("")?;
    pair.profile.drop_orphans(7)?;
    assert_eq!(audit.check(&pair)?, 0);
    audit.restart(pair)?;

    let files = [(2, "a", &b"new"[..])];
    let mut pair = Pair::new(&files)?;
    let request = pair.request(2)?;
    assert_eq!(audit.check(&pair)?, 3);
    drop(pair.fetch(&request, b"n")?);
    let source = pair.source()?;
    let stop = fail_at(Boundary::CleanupPending);
    let read = || Ok(source.clone());
    assert!(pair.profile.cancel(7, &request, read, stop).is_err());
    assert_eq!(audit.check(&pair)?, 0);
    pair = audit.restart(pair)?;
    pair.profile.cancel(7, &request, read, |_| Ok(()))?;
    audit.restart(pair)?;

    for step in [Boundary::Ambiguous, Boundary::Installed] {
        let mut pair = Pair::new(&files)?;
        let request = pair.request(2)?;
        let source = pair.source()?;
        let read = || Ok(source.clone());
        let fetched = pair.fetch(&request, b"new")?;
        let now = SystemTime::now();
        pair.profile.finish_fetch(fetched, now, |_| Ok(()))?;
        let profile = &mut pair.profile;
        profile.advance(7, &request, Goal::Verify, now, read, |_| Ok(()))?;
        let failed = profile.advance(7, &request, Goal::Commit, now, read, fail_at(step));
        assert!(failed.is_err());
        pair = audit.restart(pair)?;
        if step == Boundary::Installed {
            assert!(matches!(pair.commit(&request)?, Outcome::Recovered(_)));
            pair = audit.restart(pair)?;
            std::fs::remove_file(pair.local.join("a"))?;
            pair.survey()?;
        } else {
            let stop = fail_at(Boundary::RollingBack);
            assert!(pair.profile.rollback(7, &request, stop).is_err());
            pair = audit.restart(pair)?;
            pair.profile.rollback(7, &request, |_| Ok(()))?;
        }
        audit.restart(pair)?;
    }
    assert_eq!(audit.0.len(), 13, "{:?}", audit.0);
    Ok(())
}

/// SQLite can save a request and still return an error. Memory must then know the request too,
/// or the same file gets a second request.
#[test]
fn a_saved_request_counts_although_its_commit_failed() -> io::Result<()> {
    use super::super::stage::REQUEST;
    use crate::profile::journal::tests::directory_sync::{fail, failed, set_broken};
    let mut audit = Audit::default();

    fn cancel(pair: &mut Pair, request: &str, audit: &mut Audit) -> io::Result<()> {
        let source = pair.source()?;
        let cancelled = fail(|| {
            pair.profile
                .cancel(7, request, || Ok(source.clone()), |_| Ok(()))
        });
        assert!(failed(&cancelled.unwrap_err()));
        assert_eq!(audit.check(pair)?, 0);
        Ok(())
    }

    let mut pair = Pair::new(&FILES)?;
    let (source, revision) = (pair.source()?, pair.profile.current()?.0);
    let profile = &mut pair.profile;
    let mut prepare = || profile.prepare_local(&source, revision, "films", 2, REQUEST, |_| Ok(()));
    assert!(failed(&fail(&mut prepare).unwrap_err()));
    assert_eq!(prepare()?.outcome, Outcome::Intent);
    assert_eq!(audit.check(&pair)?, FILES[0].2.len() as u64);
    cancel(&mut pair, REQUEST, &mut audit)?;

    let mut pair = Pair::new(&FILES[..1])?;
    assert!(failed(&fail(|| pair.request(2)).unwrap_err()));
    let pending: Vec<_> = pair.profile.journal.pending_requests().cloned().collect();
    let [request] = pending.as_slice() else {
        panic!("{pending:?}");
    };
    assert_eq!(pair.profile.operation(7, request)?.outcome, Outcome::Intent);
    assert_eq!(audit.check(&pair)?, FILES[0].2.len() as u64);
    assert_eq!(pair.survey()?, [Next::Resume(request.clone())]);
    cancel(&mut pair, request, &mut audit)?;

    let mut pair = Pair::new(&FILES)?;
    let requested = fail(|| pair.request(2));
    assert!(failed(&requested.unwrap_err()));
    assert_eq!(audit.check(&pair)?, FILES[0].2.len() as u64);
    let next = pair.survey()?;
    let [Next::Resume(request)] = &next[..1] else {
        panic!("{next:?}");
    };
    let fetched = pair.fetch(request, FILES[0].2)?;
    let now = SystemTime::now();
    pair.profile.finish_fetch(fetched, now, |_| Ok(()))?;
    let source = pair.source()?;
    let read = || Ok(source.clone());
    let profile = &mut pair.profile;
    profile.advance(7, request, Goal::Verify, now, read, |_| Ok(()))?;
    let committed = profile.advance(7, request, Goal::Commit, now, read, |step| {
        if step == Boundary::Installed {
            return Err(io::Error::other("interrupted"));
        }
        Ok(())
    });
    assert!(committed.is_err());
    let recovered = fail(|| profile.advance(7, request, Goal::Commit, now, read, |_| Ok(())));
    assert!(failed(&recovered.unwrap_err()));
    assert_eq!(audit.check(&pair)?, 0);

    std::fs::remove_file(pair.local.join(FILES[0].1))?;
    let survey = pair.profile.survey(7, "films", &source, read, |step| {
        set_broken(step == Boundary::ConfirmingRemoval || step == Boundary::Recording);
        Ok(())
    });
    set_broken(false);
    assert!(failed(&survey.expect_err("a failed removal")));
    audit.restart(pair)?;
    assert!(audit.0.contains("removed"), "{:?}", audit.0);
    Ok(())
}

/// The file of an old folder, with a newer download in another folder that had its place.
#[test]
fn a_file_that_leaves_a_folder_put_back_is_recorded_there() -> io::Result<()> {
    for same in [false, true] {
        leaves_a_folder_put_back(same)?;
    }
    Ok(())
}

/// `same` gives the new folder the inode of the deleted one.
fn leaves_a_folder_put_back(same: bool) -> io::Result<()> {
    let mut pair = Pair::new(&[])?;
    pair.catalog = nested(&[(2, "a", b"one"), (3, "b", b"two")])?;
    for (id, bytes) in [(2, b"one"), (3, b"two")] {
        let request = pair.request(id)?;
        pair.complete(&request, bytes)?;
    }
    let (old, kept) = (pair.local.join("Shows/Old"), pair.local.join("Kept"));
    std::fs::rename(&old, &kept)?;
    std::fs::create_dir(&old)?;
    pair.catalog = nested(&[(2, "a", b"newer"), (3, "b", b"two")])?;
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    let request = pair.request(2)?;
    pair.complete(&request, b"newer")?;
    let deleted = pair.local.with_file_name("deleted");
    std::fs::rename(&old, &deleted)?;
    std::fs::rename(&kept, &old)?;
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    let request = pair.request(2)?;
    pair.complete(&request, b"newer")?;
    assert_eq!(std::fs::read(old.join("a"))?, b"newer");
    std::fs::rename(&old, &kept)?;
    if same {
        std::fs::remove_file(deleted.join("a"))?;
        std::fs::rename(&deleted, &old)?;
    } else {
        std::fs::create_dir(&old)?;
    }
    pair.catalog = nested(&[(2, "a", b"newest"), (3, "b", b"two")])?;
    if same {
        assert_eq!(pair.survey()?, []);
    }
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    let request = pair.request(2)?;
    pair.complete(&request, b"newest")?;
    std::fs::remove_dir_all(&old)?;
    std::fs::rename(&kept, &old)?;
    for name in ["a", "b"] {
        std::fs::remove_file(old.join(name))?;
    }
    assert_eq!(pair.survey()?, []);
    let mut pair = pair.reopen()?;
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    let left = pair.profile.plan(&pair.catalog, "films")?;
    assert!(left.iter().all(|item| item.remote != Some(3)));
    Ok(())
}
