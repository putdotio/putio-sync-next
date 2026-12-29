use super::super::removals::tests::Pair;
use super::super::{Goal, Next, Started};
use super::*;
use crate::folders::{Entry, FileId};
use crate::planner::Version;
use crate::profile::Refusal;
use std::fs;
use std::io::Write;
use std::time::SystemTime;

const SHOW: u64 = 90;
const OTHER: u64 = 91;
type File = (u64, u64, &'static str, &'static [u8]);
const FILES: [File; 4] = [
    (2, SHOW, "01.mkv", b"one"),
    (3, SHOW, "02.mkv", b"two"),
    (4, OTHER, "03.mkv", b"three"),
    (5, 0, "04.mkv", b"four"),
];

fn library(files: &[File]) -> io::Result<Catalog> {
    library_in(SHOW, files)
}

fn library_in(show: u64, files: &[File]) -> io::Result<Catalog> {
    library_for(7, show, files)
}

fn library_for(account: u64, show: u64, files: &[File]) -> io::Result<Catalog> {
    let folder = |id, name: &str| Entry {
        id: FileId::new(id),
        parent: FileId::ROOT,
        name: name.into(),
        directory: true,
        version: None,
    };
    let mut entries = vec![folder(show, "Show"), folder(OTHER, "Other")];
    entries.extend(files.iter().map(|&(id, parent, name, bytes)| Entry {
        id: FileId::new(id),
        parent: FileId::new(parent),
        name: name.into(),
        directory: false,
        version: Some(Version::of(bytes)),
    }));
    Catalog::new(account, entries)?.with_complete_trees(&[FileId::ROOT])
}

/// Every file downloaded.
fn synced() -> io::Result<Pair> {
    let mut pair = Pair::new(&[])?;
    pair.catalog = library(&FILES)?;
    for (id, _, _, bytes) in FILES {
        let request = pair.request(id)?;
        pair.complete(&request, bytes)?;
    }
    assert_eq!(pair.survey()?, []);
    Ok(pair)
}

impl Pair {
    fn delete(&mut self, path: &str) -> io::Result<()> {
        let path = self.local.join(path);
        if path.is_dir() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        }
    }

    fn read(&self, path: &str) -> Option<Vec<u8>> {
        fs::read(self.local.join(path)).ok()
    }

    pub(in crate::profile::operation) fn restore(&mut self, id: u64) -> io::Result<()> {
        self.profile.restore(&self.catalog, "films", id)
    }

    fn restore_token(&mut self) -> io::Result<String> {
        let plan = self.profile.plan_pages(&self.catalog, "films".into())?;
        Ok(plan.token.clone())
    }

    fn refuse_file(&mut self, id: u64, token: &str) {
        let error = self
            .profile
            .restore_file(&self.catalog, "films", id, token)
            .expect_err("the selection expired");
        assert!(error.to_string().starts_with("Restore expired."), "{error}");
        assert!(!self.profile.journal.has_restores());
    }

    /// The IDs of the proposed changes and the files available to restore.
    fn listed(&mut self) -> io::Result<(Vec<u64>, Vec<u64>)> {
        let plan = self.profile.plan_pages(&self.catalog, "films".into())?;
        let (changes, deleted) = plan.items.split_at(plan.changes);
        let ids = |items: &[PlanItem]| items.iter().filter_map(|item| item.remote).collect();
        let files = deleted
            .iter()
            .filter(|item| item.action != Action::Download);
        let files: Vec<_> = files.filter_map(|item| item.remote).collect();
        Ok((ids(changes), files))
    }

    fn arrives_all(&mut self, files: &[File]) -> io::Result<()> {
        for (id, _, _, bytes) in files {
            assert!(self.survey()?.contains(&Next::Download(*id)));
            let request = self.request(*id)?;
            self.complete(&request, bytes)?;
        }
        Ok(())
    }

    fn arrives(&mut self, id: u64, bytes: &[u8]) -> io::Result<()> {
        assert_eq!(self.survey()?, [Next::Download(id)]);
        let request = self.request(id)?;
        self.complete(&request, bytes)?;
        Ok(())
    }

    fn reread(&mut self) -> io::Result<Vec<Next>> {
        let reads = || crate::folders::READS.get();
        let before = reads();
        self.survey()?;
        self.profile.reads.wait_idle();
        let next = self.survey();
        assert_eq!(reads(), before, "only the worker reads whole files");
        next
    }
}

#[test]
fn a_file_selection_skips_the_folder_and_its_other_deleted_files() -> io::Result<()> {
    let mut pair = synced()?;
    pair.delete("Show")?;
    let token = pair.restore_token()?;
    pair.refuse_file(SHOW, &token);
    pair.refuse_file(5, &token);
    pair.profile
        .restore_file(&pair.catalog, "films", 2, &token)?;
    assert!(pair.profile.planned(&token).is_none());
    pair.arrives(2, b"one")?;
    assert_eq!(pair.read("Show/01.mkv"), Some(b"one".to_vec()));
    assert_eq!(pair.read("Show/02.mkv"), None);
    assert_eq!(pair.listed()?, (vec![], vec![3]));
    Ok(())
}

#[test]
fn a_file_selection_expires_with_the_plan_account_or_pair() -> io::Result<()> {
    let mut pair = synced()?;
    pair.delete("Show")?;
    let first = pair.restore_token()?;
    let token = pair.restore_token()?;
    pair.refuse_file(2, &first);
    pair.catalog = library_for(8, SHOW, &FILES)?;
    pair.refuse_file(2, &token);
    pair.catalog = library(&FILES)?;
    pair.configure("")?;
    pair.configure(&pair.films())?;
    pair.refuse_file(2, &token);
    Ok(())
}

#[test]
fn a_file_selection_cannot_follow_a_replacement_rename_or_new_version() -> io::Result<()> {
    let mut pair = synced()?;
    pair.delete("Show")?;
    let token = pair.restore_token()?;
    let replacements: [File; 4] = [
        (102, SHOW, "01.mkv", b"one"),
        (2, SHOW, "new.mkv", b"one"),
        (2, SHOW, "01.mkv", b"new"),
        (2, SHOW, "01.mkv", b"longer"),
    ];
    for replacement in replacements {
        let mut files = FILES;
        files[0] = replacement;
        pair.catalog = library(&files)?;
        pair.refuse_file(2, &token);
    }
    pair.catalog = library(&[replacements[0]])?;
    pair.refuse_file(102, &token);
    pair.catalog = library_in(2, &[(3, 2, "02.mkv", b"two")])?;
    pair.refuse_file(2, &token);
    Ok(())
}

#[test]
fn a_cancelled_update_needs_a_new_selection_after_local_deletion() -> io::Result<()> {
    for deleted in [false, true] {
        let mut pair = synced()?;
        let mut files = FILES;
        files[3].3 = b"newer";
        pair.catalog = library(&files)?;
        pair.cancel(5)?;
        let mut token = pair.restore_token()?;
        if deleted {
            pair.delete("04.mkv")?;
            pair.refuse_file(5, &token);
            token = pair.restore_token()?;
        }
        pair.profile
            .restore_file(&pair.catalog, "films", 5, &token)?;
        pair.survey()?;
        pair.arrives(5, b"newer")?;
        assert_eq!(pair.read("04.mkv"), Some(b"newer".to_vec()));
    }
    Ok(())
}

#[test]
fn a_wish_outlives_a_kill_at_every_step_until_the_file_is_published() -> io::Result<()> {
    let steps = [
        Boundary::Intent,
        Boundary::Created,
        Boundary::Allocated,
        Boundary::Staged,
        Boundary::Verified,
        Boundary::Ambiguous,
        Boundary::BeforeInstall,
        Boundary::Installed,
        Boundary::Recording,
        Boundary::Committed,
    ];
    let last = [
        Boundary::Installed,
        Boundary::Recording,
        Boundary::Committed,
    ];
    let deleted = last.map(|step| (step, true));
    let kept = steps.map(|step| (step, false));
    for (step, deleted) in kept.into_iter().chain(deleted) {
        let mut pair = synced()?;
        pair.delete("Show")?;
        assert_eq!(pair.survey()?, [], "{step:?}");
        pair = pair.reopen()?;
        assert_eq!(pair.listed()?, (vec![], vec![2, 3]), "{step:?}");
        pair.restore(2)?;
        pair.profile.stop(true)?;
        pair = pair.reopen()?;
        pair.profile.stop(false)?;
        assert_eq!(pair.survey()?, [Next::Download(2)], "{step:?}");

        let mut request = String::new();
        let crash = |at| match at == step {
            true => Err(io::Error::other("killed")),
            false => Ok(()),
        };
        let mut attempt = || -> io::Result<()> {
            let catalog = pair.catalog.clone();
            let read = || Source::new(catalog.clone(), Default::default());
            let (now, profile) = (SystemTime::now(), &mut pair.profile);
            let started = profile.request_download(&read()?, "films", 2, crash)?;
            request = started.ok_or_else(stale)?;
            let Started::Fetch(fetch) = profile.start_fetch(7, &request, now, read, crash)? else {
                return Err(stale());
            };
            let fetched = fetch.run(|| false, |_, _, stage| stage.write_all(b"one"));
            profile.finish_fetch(fetched, now, crash)?;
            profile.advance(7, &request, Goal::Verify, now, read, crash)?;
            profile.advance(7, &request, Goal::Commit, now, read, crash)?;
            Ok(())
        };
        let error = attempt().expect_err("a kill");
        assert_eq!(error.to_string(), "killed", "{step:?}");
        if deleted {
            pair.delete("Show/01.mkv")?;
        }
        pair = pair.reopen()?;
        if deleted {
            for _ in 0..2 {
                assert_eq!(pair.survey()?, [], "{step:?}");
            }
            assert_eq!(pair.listed()?, (vec![], vec![2, 3]), "{step:?}");
            continue;
        }
        for _ in 0..3 {
            for next in pair.survey()? {
                let request = match next {
                    Next::Resume(request) => request,
                    Next::Download(id) => pair.request(id)?,
                };
                assert_eq!(pair.profile.operation(7, &request)?.mapping.id, 2);
                pair.complete(&request, b"one")?;
            }
        }
        assert_eq!(pair.read("Show/01.mkv"), Some(b"one".to_vec()), "{step:?}");
        assert_eq!(pair.read("Show/02.mkv"), None);
        assert_eq!(pair.listed()?, (vec![], vec![3]), "{step:?}");

        pair.delete("Show/01.mkv")?;
        pair = pair.reopen()?;
        for _ in 0..2 {
            assert_eq!(pair.survey()?, [], "{step:?}");
        }
        assert_eq!(pair.listed()?, (vec![], vec![2, 3]), "{step:?}");
    }
    Ok(())
}

/// The reason why a wish has its own table: the journal is replayed in the order of its updates.
#[test]
fn a_recorded_removal_cannot_change_its_place_in_the_journal() -> io::Result<()> {
    let mut pair = synced()?;
    pair.delete("04.mkv")?;
    pair.survey()?;
    let removed = pair.profile.latest(7)?.expect("a removal");
    assert!(matches!(removed.outcome, Outcome::Removed(_)));
    pair.restore(5)?;
    let request = pair.request(5)?;
    pair.complete(&request, b"four")?;
    let pair = pair.reopen()?;
    let root = pair.local.with_file_name("profile");
    drop(pair.profile);
    let db = rusqlite::Connection::open(root.join("runtime.sqlite")).expect("a journal");
    let moved = "UPDATE operations SET updated=(SELECT cursor+1 FROM runtime) WHERE id=?1";
    assert_eq!(db.execute(moved, [&removed.id]).expect("an update"), 1);
    drop(db);
    assert!(Profile::open(&root).is_err());
    Ok(())
}

#[test]
fn a_folder_returns_with_everything_deleted_below_it_and_nothing_else() -> io::Result<()> {
    for recorded in [false, true] {
        let mut pair = synced()?;
        for path in ["Show", "Other", "04.mkv"] {
            pair.delete(path)?;
        }
        if recorded {
            pair.survey()?;
            pair = pair.reopen()?;
        }
        assert_eq!(pair.listed()?, (vec![], vec![5, 4, 2, 3]));
        pair.restore(SHOW)?;
        pair.restore(SHOW)?;
        for _ in 0..2 {
            pair.survey()?;
        }
        assert_eq!(pair.survey()?, [Next::Download(2), Next::Download(3)]);
        for (id, _, _, bytes) in &FILES[..2] {
            let request = pair.request(*id)?;
            pair.complete(&request, bytes)?;
        }
        assert_eq!(pair.survey()?, []);
        assert_eq!(pair.read("Show/01.mkv"), Some(b"one".to_vec()));
        assert_eq!(pair.read("Show/02.mkv"), Some(b"two".to_vec()));
        assert!(!pair.local.join("Other").try_exists()?);
        assert_eq!(pair.read("04.mkv"), None);
        assert_eq!(pair.listed()?.1.len(), 2);
    }
    Ok(())
}

#[test]
fn a_restore_never_replaces_a_file_that_took_the_name() -> io::Result<()> {
    let mut pair = synced()?;
    pair.delete("04.mkv")?;
    pair.survey()?;
    pair.restore(5)?;
    let request = pair.request(5)?;
    let catalog = pair.catalog.clone();
    let read = || Source::new(catalog.clone(), Default::default());
    let now = SystemTime::now();
    let started = pair
        .profile
        .start_fetch(7, &request, now, read, |_| Ok(()))?;
    let Started::Fetch(fetch) = started else {
        panic!("nothing to fetch");
    };
    let fetched = fetch.run(|| false, |_, _, stage| stage.write_all(b"four"));
    let target = pair.local.join("04.mkv");
    let profile = &mut pair.profile;
    profile.finish_fetch(fetched, now, |_| Ok(()))?;
    profile.advance(7, &request, Goal::Verify, now, read, |_| Ok(()))?;
    let late = |phase| match phase {
        Boundary::BeforeInstall => fs::write(&target, b"mine"),
        _ => Ok(()),
    };
    let result = profile.advance(7, &request, Goal::Commit, now, read, late);
    assert!(result.is_err());
    for _ in 0..3 {
        assert_eq!(pair.reread()?, []);
        assert_eq!(pair.read("04.mkv"), Some(b"mine".to_vec()));
    }
    assert_eq!(pair.listed()?, (vec![5], vec![]));
    pair.delete("04.mkv")?;
    let next = pair.reread()?;
    assert_eq!(next.len(), 1, "{next:?}");
    Ok(())
}

#[test]
fn the_newest_version_returns_and_a_file_that_left_put_io_does_not() -> io::Result<()> {
    let mut pair = synced()?;
    pair.delete("04.mkv")?;
    pair.survey()?;
    pair.restore(5)?;
    let old = pair.request(5)?;
    let mut files = FILES;
    files[3].3 = b"newer";
    pair.catalog = library(&files)?;
    let mut pair = pair.reopen()?;
    assert_eq!(pair.survey()?, [Next::Download(5)]);
    assert_eq!(pair.profile.operation(7, &old)?.outcome, Outcome::Dropped);
    let request = pair.request(5)?;
    pair.complete(&request, b"newer")?;
    assert_eq!(pair.read("04.mkv"), Some(b"newer".to_vec()));

    pair.delete("04.mkv")?;
    pair.survey()?;
    pair.restore(5)?;
    pair.catalog = library(&files[..3])?;
    assert_eq!(pair.survey()?, []);
    pair.catalog = library(&files)?;
    let mut pair = pair.reopen()?;
    assert_eq!(pair.survey()?, []);
    assert_eq!(pair.listed()?, (vec![], vec![5]));
    Ok(())
}

#[test]
fn a_file_that_the_user_puts_back_counts_as_synced_only_with_the_same_bytes() -> io::Result<()> {
    for wanted in [false, true] {
        let mut pair = synced()?;
        pair.delete("04.mkv")?;
        pair.survey()?;
        if wanted {
            pair.restore(5)?;
        }
        fs::write(pair.local.join("04.mkv"), b"fork")?;
        assert_eq!(pair.reread()?, []);
        assert_eq!(pair.listed()?, (vec![5], vec![]), "wanted: {wanted}");
        let plan = pair.profile.plan(&pair.catalog, "films")?;
        assert_eq!(plan[0].action, Action::Conflict);

        fs::write(pair.local.join("04.mkv"), b"four")?;
        assert_eq!(pair.reread()?, []);
        assert_eq!(pair.listed()?, (vec![], vec![]), "wanted: {wanted}");
        pair.delete("04.mkv")?;
        assert_eq!(pair.reread()?, [], "wanted: {wanted}");
        assert_eq!(pair.listed()?, (vec![], vec![5]), "wanted: {wanted}");
    }
    Ok(())
}

#[test]
fn a_restore_is_refused_in_plain_words() -> io::Result<()> {
    let mut pair = synced()?;
    pair.delete("04.mkv")?;
    pair.survey()?;
    let refused = |pair: &mut Pair, id| pair.restore(id).expect_err("a refusal").to_string();
    for id in [2, SHOW, 1234] {
        let text = refused(&mut pair, id);
        assert!(text.contains("can be restored"), "{text}");
    }
    let text = refused(&mut pair, 0);
    assert!(text.contains("does not restore everything"), "{text}");
    pair.profile.stop(true)?;
    let text = refused(&mut pair, 5);
    assert!(text.contains("Sync stopped"), "{text}");
    pair.profile.stop(false)?;
    let two_way = pair.films().replace("'download'", "'two-way'");
    pair.configure(&two_way)?;
    let text = refused(&mut pair, 5);
    assert!(text.contains("only in download-only"), "{text}");
    assert_eq!(pair.listed()?.1, [0; 0]);
    let films = pair.films();
    pair.configure(&films)?;
    assert_eq!(pair.survey()?, []);
    Ok(())
}

#[test]
fn a_file_that_moved_inside_the_folder_was_not_deleted() -> io::Result<()> {
    let mut pair = synced()?;
    fs::rename(pair.local.join("Show"), pair.local.join("Moved"))?;
    assert_eq!(pair.survey()?, []);
    assert_eq!(pair.listed()?.1, [0; 0]);
    assert!(pair.restore(SHOW).is_err());
    Ok(())
}

#[test]
fn a_folder_that_was_away_returns_with_its_records() -> io::Result<()> {
    let mut pair = synced()?;
    let (show, away) = (pair.local.join("Show"), pair.private("away"));
    fs::rename(&show, &away)?;
    pair.survey()?;
    assert_eq!(pair.listed()?, (vec![], vec![2, 3]));
    let latest = pair.profile.latest(7)?.expect("a download");
    assert!(matches!(latest.outcome, Outcome::Committed(_)));
    fs::rename(&away, &show)?;
    let mut files = FILES;
    files[0].3 = b"newer";
    pair.catalog = library(&files)?;
    assert_eq!(pair.reread()?, [Next::Download(2)]);
    assert_eq!(pair.listed()?, (vec![2], vec![]));
    Ok(())
}

#[test]
fn a_file_deleted_with_its_folder_stays_known_when_it_moves_on_put_io() -> io::Result<()> {
    let mut pair = synced()?;
    pair.delete("Show")?;
    let mut files = FILES;
    files[0].1 = OTHER;
    pair.catalog = library(&files)?;
    pair.survey()?;
    let mut pair = pair.reopen()?;
    assert_eq!(pair.survey()?, []);
    assert_eq!(pair.listed()?, (vec![], vec![2, 3]));
    pair.restore(OTHER)?;
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    let request = pair.request(2)?;
    pair.complete(&request, b"one")?;
    assert_eq!(pair.read("Other/01.mkv"), Some(b"one".to_vec()));
    assert!(!pair.local.join("Show").try_exists()?);
    Ok(())
}

#[test]
fn a_restored_file_that_is_deleted_at_once_stays_deleted() -> io::Result<()> {
    let mut pair = synced()?;
    pair.delete("04.mkv")?;
    pair.survey()?;
    pair.restore(5)?;
    let request = pair.request(5)?;
    pair.complete(&request, b"four")?;
    pair.delete("04.mkv")?;
    let mut pair = pair.reopen()?;
    for _ in 0..2 {
        assert_eq!(pair.survey()?, []);
    }
    assert_eq!(pair.listed()?, (vec![], vec![5]));
    Ok(())
}

#[test]
fn a_profile_from_before_restores_keeps_its_deleted_files() -> io::Result<()> {
    let mut pair = synced()?;
    pair.delete("04.mkv")?;
    pair.survey()?;
    let root = pair.local.with_file_name("profile");
    drop(pair.profile);
    let db = rusqlite::Connection::open(root.join("runtime.sqlite")).expect("a journal");
    db.execute_batch("DROP TABLE restores; PRAGMA user_version=5")
        .expect("an earlier journal");
    drop(db);
    pair.profile = Profile::open(&root)?;
    assert_eq!(pair.listed()?, (vec![], vec![5]));
    pair.restore(5)?;
    assert_eq!(pair.survey()?, [Next::Download(5)]);
    Ok(())
}

/// The user puts an old folder back after a file was restored into a new one with its name.
#[test]
fn a_file_deleted_from_a_folder_put_back_stays_deleted() -> io::Result<()> {
    for recorded in [false, true] {
        let mut pair = synced()?;
        let (show, away) = (pair.local.join("Show"), pair.private("away"));
        fs::rename(&show, &away)?;
        pair.survey()?;
        pair.restore(2)?;
        pair.arrives(2, b"one")?;
        if recorded {
            pair.delete("Show/01.mkv")?;
            pair.survey()?;
        }
        pair.delete("Show")?;
        fs::rename(&away, &show)?;
        assert_eq!(pair.reread()?, []);
        assert_eq!(pair.listed()?, (vec![], vec![]));
        pair.delete("Show/01.mkv")?;
        pair.delete("04.mkv")?;
        assert_eq!(pair.survey()?, []);
        assert_eq!(pair.survey()?, []);
        let mut pair = pair.reopen()?;
        assert_eq!(pair.survey()?, []);
        assert_eq!(pair.profile.plan(&pair.catalog, "films")?, []);
        assert_eq!(pair.listed()?, (vec![], vec![5, 2]));
        pair.restore(2)?;
        pair.arrives(2, b"one")?;
        assert_eq!(pair.read("Show/01.mkv"), Some(b"one".to_vec()));
    }
    Ok(())
}

/// The user writes another file into the deleted one and moves it, so both have the same number.
#[test]
fn a_file_returns_although_another_file_has_its_number() -> io::Result<()> {
    let mut pair = synced()?;
    fs::write(pair.local.join("Show/01.mkv"), b"six")?;
    let new = pair.local.join("Other/06.mkv");
    fs::rename(pair.local.join("Show/01.mkv"), &new)?;
    let mut files = FILES.to_vec();
    files.push((6, OTHER, "06.mkv", b"six"));
    pair.catalog = library(&files)?;
    assert_eq!(pair.reread()?, []);
    assert_eq!(pair.listed()?, (vec![], vec![2]));
    pair.restore(2)?;
    pair.survey()?;
    pair.arrives(2, b"one")?;
    assert_eq!(pair.survey()?, []);
    assert_eq!(pair.read("Show/01.mkv"), Some(b"one".to_vec()));
    assert_eq!(fs::read(new)?, b"six");
    Ok(())
}

#[test]
fn a_listing_from_before_a_wish_does_not_end_it() -> io::Result<()> {
    for reopened in [false, true] {
        let mut pair = synced()?;
        pair.delete("04.mkv")?;
        pair.survey()?;
        let old = library(&FILES[..3])?;
        pair.catalog = library(&FILES)?;
        pair.restore(5)?;
        let new = std::mem::replace(&mut pair.catalog, old);
        if reopened {
            pair = pair.reopen()?;
        }
        assert_eq!(pair.survey()?, []);
        pair.catalog = new;
        assert_eq!(pair.survey()?, [Next::Download(5)], "{reopened}");

        pair.catalog = library(&FILES[..3])?;
        assert_eq!(pair.survey()?, []);
        pair.catalog = library(&FILES)?;
        assert_eq!(pair.survey()?, [], "{reopened}");
    }
    Ok(())
}

#[test]
fn a_wish_ends_with_its_pair_or_mode_and_outlives_a_pause() -> io::Result<()> {
    for (case, kept) in [("removed", false), ("two-way", false), ("paused", true)] {
        for crash in [false, true] {
            let mut pair = synced()?;
            pair.delete("04.mkv")?;
            pair.survey()?;
            pair.restore(5)?;
            let films = pair.films();
            let pause = |pair: &mut Pair, paused| {
                let revision = pair.profile.current()?.0;
                let (profile, catalog) = (&mut pair.profile, &pair.catalog);
                profile.pause(catalog, revision, "films", paused)
            };
            let wishes = |pair: &Pair| {
                let path = pair.private("runtime.sqlite");
                let db = rusqlite::Connection::open(path).expect("a journal");
                let count = db.query_row("SELECT COUNT(*) FROM restores", [], |row| {
                    row.get::<_, u64>(0)
                });
                count.expect("a count")
            };
            let path = pair.private("runtime.sqlite");
            let scope: Vec<u8> = rusqlite::Connection::open(&path)
                .and_then(|db| db.query_row("SELECT scope FROM restores", [], |row| row.get(0)))
                .expect("a wish");
            match case {
                "removed" => pair.configure("")?,
                "two-way" => pair.configure(&films.replace("'download'", "'two-way'"))?,
                _ => pause(&mut pair, true)?,
            }
            assert_eq!(wishes(&pair), u64::from(kept), "{case}");
            if crash {
                let root = pair.private("");
                drop(pair.profile);
                rusqlite::Connection::open(&path)
                    .and_then(|db| {
                        let add = "INSERT OR IGNORE INTO restores VALUES (?1,?2)";
                        db.execute(add, rusqlite::params![scope, 5])
                    })
                    .expect("a wish from before the crash");
                pair.profile = Profile::open(&root)?;
                assert_eq!(wishes(&pair), u64::from(kept), "{case}");
            }
            if kept {
                pause(&mut pair, false)?;
                pair.reread()?;
                pair.arrives(5, b"four")?;
            } else {
                pair.configure(&films)?;
                assert_eq!(pair.reread()?, [], "{case}");
                assert_eq!(pair.listed()?, (vec![], vec![5]), "{case}");
            }
        }
    }
    Ok(())
}

#[test]
fn a_wish_waits_for_an_absent_drive() -> io::Result<()> {
    let mut pair = synced()?;
    pair.delete("Show")?;
    pair.survey()?;
    pair.restore(2)?;
    let away = pair.private("drive");
    fs::rename(&pair.local, &away)?;
    for _ in 0..2 {
        assert!(pair.survey().is_err());
        pair = pair.reopen()?;
    }
    assert!(!pair.local.try_exists()?);
    fs::rename(&away, &pair.local)?;
    pair.arrives(2, b"one")?;
    assert_eq!(pair.read("Show/01.mkv"), Some(b"one".to_vec()));
    Ok(())
}

/// Sync gives a file another local name when a similar one is taken.
#[test]
fn a_restored_file_arrives_beside_a_similar_name() -> io::Result<()> {
    let names = [
        ("Film.mkv", "FILM.mkv"),
        ("Caf\u{e9}.mkv", "Cafe\u{301}.mkv"),
        ("Cafe\u{301}.mkv", "Caf\u{e9}.mkv"),
    ];
    for (name, other) in names {
        let mut pair = Pair::new(&[(5, name, b"four")])?;
        pair.arrives(5, b"four")?;
        pair.delete(name)?;
        pair.survey()?;
        fs::write(pair.local.join(other), b"mine")?;
        assert_eq!(pair.reread()?, [], "{name}");
        assert_eq!(pair.listed()?, (vec![], vec![5]), "{name}");
        pair.restore(5)?;
        let mut pair = pair.reopen()?;
        pair.arrives(5, b"four")?;
        assert_eq!(pair.reread()?, [], "{name}");
        let mut found = Vec::new();
        for entry in fs::read_dir(&pair.local)? {
            let entry = entry?;
            if !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".putio-sync")
            {
                found.push(fs::read(entry.path())?);
            }
        }
        found.sort();
        assert_eq!(found, [b"four", b"mine"], "{name}");
        assert_eq!(pair.read(other), Some(b"mine".to_vec()));
        assert_eq!(pair.listed()?, (vec![], vec![]), "{name}");
    }
    Ok(())
}

#[test]
fn a_requested_file_shows_as_a_download_and_folders_show_their_ids() -> io::Result<()> {
    let mut pair = synced()?;
    pair.delete("Show/01.mkv")?;
    pair.delete("Other")?;
    let shown = |pair: &mut Pair| -> io::Result<_> {
        let plan = pair.profile.plan_pages(&pair.catalog, "films".into())?;
        let items = plan.items.iter();
        let items = items.map(|item| (item.path.display().to_string(), item.remote, item.action));
        Ok((items.collect::<Vec<_>>(), plan.changes))
    };
    let folder = |name: &str, id| (name.to_owned(), Some(id), Action::Download);
    let file = |name: &str, id| (name.to_owned(), Some(id), MISSING);
    let deleted = [
        folder("Other", OTHER),
        file("Other/03.mkv", 4),
        folder("Show", SHOW),
        file("Show/01.mkv", 2),
    ];
    assert_eq!(shown(&mut pair)?, (deleted.to_vec(), 0));
    pair.restore(2)?;
    let wanted = ("Show/01.mkv".to_owned(), Some(2), Action::Download);
    let mut expected = vec![wanted];
    expected.extend_from_slice(&deleted[..2]);
    assert_eq!(shown(&mut pair)?, (expected, 1));
    Ok(())
}

#[test]
fn many_removals_in_many_folders_are_recorded_in_turns() -> io::Result<()> {
    let folder = |id, name: String| Entry {
        id: FileId::new(id),
        parent: FileId::ROOT,
        name,
        directory: true,
        version: None,
    };
    let count = RECORDS as u64 + 10;
    let mut entries: Vec<_> = (0..3)
        .map(|at| folder(90 + at, format!("Season {at}")))
        .collect();
    entries.extend((0..count).map(|at| Entry {
        id: FileId::new(1000 + at),
        parent: FileId::new(90 + at % 3),
        name: format!("{at}.mkv"),
        directory: false,
        version: Some(Version::of(b"one")),
    }));
    let mut pair = Pair::new(&[])?;
    pair.catalog = Catalog::new(7, entries)?.with_complete_trees(&[FileId::ROOT])?;
    for at in 0..count {
        let request = pair.request(1000 + at)?;
        pair.complete(&request, b"one")?;
    }
    for at in 0..count {
        pair.delete(&format!("Season {}/{at}.mkv", at % 3))?;
    }
    for left in [10, 0, 0] {
        assert_eq!(pair.survey()?, []);
        let items = pair.profile.plan(&pair.catalog, "films")?;
        assert_eq!(items.len(), left);
        assert_eq!(pair.listed()?.1.len() as u64, count);
        pair = pair.reopen()?;
    }
    Ok(())
}

#[test]
fn a_file_that_returns_elsewhere_before_the_second_scan_is_not_recorded() -> io::Result<()> {
    let mut pair = synced()?;
    let (film, away) = (pair.local.join("Show/01.mkv"), pair.private("away"));
    let moved = pair.local.join("Other/01.mkv");
    fs::rename(&film, &away)?;
    let catalog = pair.catalog.clone();
    let read = || Source::new(catalog.clone(), Default::default());
    let mut scans = 0;
    let survey = pair.profile.survey(7, "films", &read()?, read, |step| {
        if step == Boundary::ConfirmingRemoval {
            scans += 1;
            fs::rename(&away, &moved)?;
        }
        Ok(())
    })?;
    assert_eq!(scans, 1);
    assert_eq!(survey.removed, None);
    let latest = pair.profile.latest(7)?.expect("a download");
    assert!(matches!(latest.outcome, Outcome::Committed(_)));
    assert_eq!(pair.listed()?.1, [0; 0]);
    assert_eq!(fs::read(moved)?, b"one");
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Asked {
    Before,
    /// Its download runs while the ID changes.
    Running,
    /// With the new ID, before Sync recorded it.
    After,
}

#[test]
fn a_wish_follows_a_file_to_its_new_id() -> io::Result<()> {
    for bytes in [&b"four"[..], b"newer"] {
        for asked in [Asked::Before, Asked::Running, Asked::After] {
            for reopened in [false, true] {
                let case = format!("{bytes:?} {asked:?} {reopened}");
                let mut pair = synced()?;
                pair.delete("04.mkv")?;
                pair.survey()?;
                if asked != Asked::After {
                    pair.restore(5)?;
                }
                let mut files = FILES;
                files[3] = (50, 0, "04.mkv", bytes);
                if asked == Asked::Running {
                    let request = pair.request(5)?;
                    let source = Source::new(pair.catalog.clone(), Default::default())?;
                    let (now, read) = (SystemTime::now(), || Ok(source.clone()));
                    let started = pair
                        .profile
                        .start_fetch(7, &request, now, read, |_| Ok(()))?;
                    pair.catalog = library(&files)?;
                    assert_eq!(pair.survey()?, [], "{case}");
                    drop(started);
                    pair = pair.reopen()?;
                }
                pair.catalog = library(&files)?;
                if asked == Asked::After && bytes == b"four" {
                    pair.restore(50)?;
                }
                assert_eq!(pair.listed()?, (vec![50], vec![]), "{case}");
                assert_eq!(pair.survey()?, [Next::Download(50)], "{case}");
                if reopened {
                    pair = pair.reopen()?;
                }
                pair.arrives(50, bytes)?;
                assert_eq!(pair.read("04.mkv"), Some(bytes.to_vec()), "{case}");
                assert_eq!(pair.reread()?, [], "{case}");
                assert_eq!(pair.listed()?, (vec![], vec![]), "{case}");
                pair.delete("04.mkv")?;
                for _ in 0..2 {
                    assert_eq!(pair.survey()?, [], "{case}");
                    pair = pair.reopen()?;
                }
                assert_eq!(pair.listed()?, (vec![], vec![50]), "{case}");
            }
        }
    }
    Ok(())
}

#[test]
fn a_restore_works_in_a_folder_that_was_created_again_with_new_ids() -> io::Result<()> {
    let new = [
        (102, 190, "01.mkv", &b"one"[..]),
        (103, 190, "02.mkv", b"newer"),
        FILES[2],
        FILES[3],
    ];
    for (recorded, before, reopened) in [
        (true, true, false),
        (true, true, true),
        (true, false, true),
        (false, false, false),
        (false, false, true),
    ] {
        let case = format!("{recorded} {before} {reopened}");
        let mut pair = synced()?;
        if recorded {
            for path in ["Show/01.mkv", "Show/02.mkv"] {
                pair.delete(path)?;
            }
            pair.survey()?;
        }
        pair.delete("Show")?;
        if before {
            pair.restore(SHOW)?;
        }
        pair.catalog = library_in(190, &new)?;
        if !before {
            assert_eq!(pair.listed()?.1, [102, 103], "{case}");
            pair.restore(190)?;
        }
        pair.survey()?;
        if reopened {
            pair = pair.reopen()?;
        }
        assert_eq!(pair.survey()?[0], Next::Download(102), "{case}");
        let request = pair.request(102)?;
        pair.complete(&request, b"one")?;
        pair.arrives(103, b"newer")?;
        assert_eq!(pair.read("Show/02.mkv"), Some(b"newer".to_vec()), "{case}");
        assert_eq!(pair.read("Show/01.mkv"), Some(b"one".to_vec()), "{case}");
        pair.delete("Show/01.mkv")?;
        pair.survey()?;
        let mut pair = pair.reopen()?;
        assert!(!pair.survey()?.contains(&Next::Download(102)), "{case}");
        assert!(pair.listed()?.1.contains(&102), "{case}");
    }
    Ok(())
}

/// A removal is recorded only for a version that Sync may download, also under a new ID.
#[test]
fn a_cancelled_version_keeps_a_deleted_file_unrecorded_under_any_id() -> io::Result<()> {
    for renewed in [false, true] {
        let mut pair = synced()?;
        let mut files = FILES;
        files[3].3 = b"newer";
        pair.catalog = library(&files)?;
        assert_eq!(pair.survey()?, [Next::Download(5)]);
        let request = pair.request(5)?;
        let source = Source::new(pair.catalog.clone(), Default::default())?;
        let profile = &mut pair.profile;
        profile.cancel(7, &request, || Ok(source.clone()), |_| Ok(()))?;
        if renewed {
            files[3].0 = 50;
            pair.catalog = library(&files)?;
        }
        pair.delete("04.mkv")?;
        for _ in 0..2 {
            assert_eq!(pair.survey()?, [], "{renewed}");
            let latest = pair.profile.latest(7)?.expect("a request");
            assert!(!matches!(latest.outcome, Outcome::Removed(_)), "{renewed}");
            pair = pair.reopen()?;
        }
        files[3].3 = b"newest";
        pair.catalog = library(&files)?;
        assert_eq!(pair.survey()?, [], "{renewed}");
        pair.arrives(files[3].0, b"newest")?;
        assert_eq!(pair.read("04.mkv"), Some(b"newest".to_vec()));
    }
    Ok(())
}

impl Pair {
    /// Act like a file system that gave the inode of this deleted file to another item.
    pub(in crate::profile::operation) fn reuse(self, id: u64, inode: u64) -> io::Result<Self> {
        let root = self.private("");
        let path = self.private("runtime.sqlite");
        let Self {
            _temp,
            local,
            profile,
            catalog,
        } = self;
        drop(profile);
        let db = rusqlite::Connection::open(path).expect("a journal");
        let rows = |table: &str, column: &str| -> Vec<(i64, serde_json::Value)> {
            let mut select = db
                .prepare(&format!("SELECT rowid,{column} FROM {table}"))
                .expect("a table");
            let rows = select
                .query_map([], |row| Ok((row.get(0)?, row.get::<_, Vec<u8>>(1)?)))
                .expect("rows");
            rows.map(|row| {
                let (at, data) = row.expect("a row");
                (at, serde_json::from_slice(&data).expect("JSON"))
            })
            .collect()
        };
        let save = |table: &str, column: &str, at: i64, value: &serde_json::Value| {
            let data = serde_json::to_vec(value).expect("JSON");
            let update = format!("UPDATE {table} SET {column}=?2 WHERE rowid=?1");
            db.execute(&update, rusqlite::params![at, data])
                .expect("an update");
        };
        let mut changed = 0;
        for (at, mut op) in rows("operations", "data") {
            if op["mapping"]["id"] == id {
                for outcome in ["Committed", "Recovered", "Removed"] {
                    if let Some(file) = op["outcome"].get_mut(outcome) {
                        file["identity"] = inode.into();
                        changed += 1;
                    }
                }
                save("operations", "data", at, &op);
            }
        }
        assert!(changed > 0);
        for (at, mut files) in rows("directories", "files") {
            if let Some(file) = files.get_mut(id.to_string()) {
                file["identity"] = inode.into();
                save("directories", "files", at, &files);
            }
        }
        drop(db);
        Ok(Self {
            _temp,
            local,
            profile: Profile::open(&root)?,
            catalog,
        })
    }

    pub(in crate::profile::operation) fn inode(&self, path: &str) -> io::Result<u64> {
        use std::os::unix::fs::MetadataExt;
        Ok(fs::metadata(self.local.join(path))?.ino())
    }
}

/// ext4 gives the inode of a deleted file to the next new file at once.
#[test]
fn a_deleted_file_is_known_although_another_item_has_its_inode() -> io::Result<()> {
    for (folder, item, bytes) in [
        (false, "Other/03.mkv", None),
        (false, "Show/mine", Some(&b"longer"[..])),
        (false, "Show/mine", Some(b"six")),
        (false, "Other/mine", Some(b"six")),
        (false, "Show/folder", None),
        (true, "Other/mine", Some(b"longer")),
        (true, "Other/mine", Some(b"six")),
        (true, "Other", None),
    ] {
        let case = format!("{folder} {item} {bytes:?}");
        let mut pair = synced()?;
        pair.delete(if folder { "Show" } else { "Show/02.mkv" })?;
        match bytes {
            Some(bytes) => fs::write(pair.local.join(item), bytes)?,
            None if item == "Show/folder" => fs::create_dir(pair.local.join(item))?,
            None => (),
        }
        let inode = pair.inode(item)?;
        let mut pair = pair.reuse(3, inode)?;
        for _ in 0..3 {
            assert_eq!(pair.reread()?, [], "{case}");
        }
        let gone = if folder { vec![2, 3] } else { vec![3] };
        assert_eq!(pair.listed()?, (vec![], gone), "{case}");
        pair.restore(3)?;
        pair.arrives(3, b"two")?;
        assert_eq!(pair.reread()?, [], "{case}");
        assert_eq!(pair.read("Show/02.mkv"), Some(b"two".to_vec()), "{case}");
        if let Some(bytes) = bytes {
            assert_eq!(pair.read(item), Some(bytes.to_vec()), "{case}");
        }
        assert!(!pair.listed()?.1.contains(&3), "{case}");
    }
    Ok(())
}

/// The deleted file's inode belongs to a file that another program put in place of a synced one.
#[test]
fn a_deleted_file_returns_although_a_replaced_file_has_its_inode() -> io::Result<()> {
    for bytes in [&b"longer"[..], b"six"] {
        let mut pair = synced()?;
        pair.delete("Show/02.mkv")?;
        fs::write(pair.private("copy"), bytes)?;
        fs::rename(pair.private("copy"), pair.local.join("Show/01.mkv"))?;
        let inode = pair.inode("Show/01.mkv")?;
        let mut pair = pair.reuse(3, inode)?;
        for _ in 0..3 {
            assert_eq!(pair.reread()?, []);
        }
        assert_eq!(pair.listed()?, (vec![2], vec![3]));
        pair.restore(3)?;
        pair.arrives(3, b"two")?;
        assert_eq!(pair.reread()?, []);
        assert_eq!(pair.read("Show/01.mkv"), Some(bytes.to_vec()));
    }
    let mut pair = synced()?;
    fs::rename(
        pair.local.join("Show/02.mkv"),
        pair.local.join("Show/01.mkv"),
    )?;
    for _ in 0..3 {
        assert_eq!(pair.reread()?, []);
        assert_eq!(pair.listed()?, (vec![2, 3], vec![]));
    }
    Ok(())
}

#[test]
fn a_moved_file_that_sync_has_to_read_again_is_not_deleted() -> io::Result<()> {
    for target in ["Show/moved", "Other/moved"] {
        let mut pair = synced()?;
        fs::rename(pair.local.join("Show/02.mkv"), pair.local.join(target))?;
        let plan = pair.profile.plan(&pair.catalog, "films")?;
        assert_eq!(plan[0].action, Action::Checking, "{target}");
        for _ in 0..3 {
            assert_eq!(pair.reread()?, [], "{target}");
            assert_eq!(pair.listed()?, (vec![3], vec![]), "{target}");
        }
        assert!(pair.restore(3).is_err());
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Left {
    Deleted,
    /// Deleted on put.io first, then here.
    DeletedTwice,
    /// A program wrote a copy and renamed it over the file.
    Saved(&'static [u8]),
}

/// A download gets the inode that Sync still has in the record of another file.
#[test]
fn a_download_finishes_with_the_saved_inode_of_another_file() -> io::Result<()> {
    for left in [
        Left::Deleted,
        Left::DeletedTwice,
        Left::Saved(b"longer"),
        Left::Saved(b"six"),
        Left::Saved(b"two"),
    ] {
        for verified in [false, true] {
            let case = format!("{left:?} {verified}");
            let mut pair = synced()?;
            let mut files = FILES.to_vec();
            files[0].3 = b"newer";
            pair.catalog = library(&files)?;
            assert_eq!(pair.survey()?, [Next::Download(2)], "{case}");
            let request = pair.request(2)?;
            let fetched = pair.fetch(&request, b"newer")?;
            let inode = match fetched.operation().outcome {
                Outcome::Allocated(inode) => inode,
                outcome => panic!("{outcome:?}"),
            };
            if verified {
                let now = SystemTime::now();
                pair.profile.finish_fetch(fetched, now, |_| Ok(()))?;
            } else {
                drop(fetched);
            }
            match left {
                Left::Saved(bytes) => {
                    fs::write(pair.private("copy"), bytes)?;
                    fs::rename(pair.private("copy"), pair.local.join("Show/02.mkv"))?;
                }
                _ => pair.delete("Show/02.mkv")?,
            }
            if left == Left::DeletedTwice {
                files.remove(1);
                pair.catalog = library(&files)?;
            }
            let mut pair = pair.reuse(3, inode)?;
            pair.profile.reads.wait_idle();
            pair.reread()?;
            pair.complete(&request, b"newer")?;
            assert_eq!(pair.read("Show/01.mkv"), Some(b"newer".to_vec()), "{case}");
            assert_eq!(pair.inode("Show/01.mkv")?, inode, "{case}");
            for _ in 0..2 {
                assert_eq!(pair.reread()?, [], "{case}");
                pair = pair.reopen()?;
            }
            match left {
                Left::Deleted => {
                    assert_eq!(pair.listed()?, (vec![], vec![3]), "{case}");
                    pair.restore(3)?;
                    pair.arrives(3, b"two")?;
                }
                Left::DeletedTwice => assert_eq!(pair.listed()?, (vec![], vec![]), "{case}"),
                Left::Saved(bytes) => {
                    assert_eq!(pair.read("Show/02.mkv"), Some(bytes.to_vec()), "{case}");
                    assert_eq!(pair.listed()?.1, [0; 0], "{case}");
                }
            }
            files[0].3 = b"newest";
            pair.catalog = library(&files)?;
            pair.reread()?;
            pair.arrives(2, b"newest")?;
            assert_eq!(pair.reread()?, [], "{case}");
        }
    }
    Ok(())
}

/// Equal bytes do not make another synced file the deleted one.
#[test]
fn a_deleted_file_is_known_although_its_twin_has_its_inode() -> io::Result<()> {
    for folder in [SHOW, OTHER] {
        let mut pair = synced()?;
        let mut files = FILES.to_vec();
        files.push((6, folder, "twin.mkv", b"two"));
        pair.catalog = library(&files)?;
        pair.arrives(6, b"two")?;
        pair.delete("Show/02.mkv")?;
        let name = if folder == SHOW { "Show" } else { "Other" };
        let inode = pair.inode(&format!("{name}/twin.mkv"))?;
        let mut pair = pair.reuse(3, inode)?;
        for _ in 0..2 {
            assert_eq!(pair.reread()?, []);
        }
        assert_eq!(pair.listed()?, (vec![], vec![3]));
        pair.restore(3)?;
        pair.arrives(3, b"two")?;
        assert_eq!(pair.reread()?, []);
        assert_eq!(pair.listed()?, (vec![], vec![]));
    }
    Ok(())
}

#[test]
fn a_moved_file_with_a_second_link_is_not_deleted() -> io::Result<()> {
    for link in ["profile/link", "films/link"] {
        for target in ["Show/moved", "Other/moved"] {
            let mut pair = synced()?;
            let film = pair.local.join("Show/02.mkv");
            fs::hard_link(&film, pair.local.with_file_name("").join(link))?;
            fs::rename(&film, pair.local.join(target))?;
            for _ in 0..3 {
                assert_eq!(pair.reread()?, [], "{link} {target}");
                assert_eq!(pair.listed()?, (vec![3], vec![]), "{link} {target}");
                pair = pair.reopen()?;
            }
            let latest = pair.profile.latest(7)?.expect("a download");
            assert!(matches!(latest.outcome, Outcome::Committed(_)));
        }
    }
    Ok(())
}

/// Another program's file has the saved inode of a file that is still in its place.
#[test]
fn a_file_with_a_stale_saved_inode_is_compared_by_its_bytes() -> io::Result<()> {
    for (bytes, action) in [(&b"six"[..], None), (b"new", Some(Action::Conflict))] {
        let mut pair = synced()?;
        fs::write(pair.private("copy"), b"own")?;
        fs::rename(pair.private("copy"), pair.local.join("Show/02.mkv"))?;
        fs::write(pair.local.join("Show/06.mkv"), bytes)?;
        let mut files = FILES.to_vec();
        files.push((6, SHOW, "06.mkv", b"six"));
        pair.catalog = library(&files)?;
        let inode = pair.inode("Show/06.mkv")?;
        let mut pair = pair.reuse(3, inode)?;
        let shown = |pair: &Pair| -> io::Result<_> {
            let plan = pair.profile.plan(&pair.catalog, "films")?;
            let found = plan.iter().find(|item| item.remote == Some(6));
            Ok(found.map(|item| item.action))
        };
        assert_eq!(shown(&pair)?, Some(Action::Checking));
        for _ in 0..3 {
            assert_eq!(pair.reread()?, []);
        }
        assert_eq!(shown(&pair)?, action);
        assert_eq!(pair.read("Show/06.mkv"), Some(bytes.to_vec()));
    }
    Ok(())
}

/// A deleted folder stays deleted with everything that put.io adds or changes in it.
#[test]
fn a_new_version_in_a_deleted_folder_waits_for_a_restore() -> io::Result<()> {
    let states = [(false, false), (false, true), (true, false), (true, true)];
    for (recorded, renewed) in states {
        for (choice, reopen) in [(2, false), (2, true), (SHOW, false), (SHOW, true)] {
            let case = format!("{recorded} {renewed} {choice} {reopen}");
            let mut pair = synced()?;
            if recorded {
                pair.delete("Show/01.mkv")?;
                pair.survey()?;
            }
            pair.delete("Show")?;
            let mut files = FILES.to_vec();
            files[0].3 = b"newer";
            if renewed {
                files[0].0 = 102;
            }
            files.push((6, SHOW, "05.mkv", b"added"));
            pair.catalog = library(&files)?;
            let id = files[0].0;
            for _ in 0..2 {
                assert_eq!(pair.listed()?, (vec![], vec![id, 3, 6]), "{case}");
                assert_eq!(pair.survey()?, [], "{case}");
                pair = pair.again(reopen)?;
            }
            assert!(!pair.local.join("Show").try_exists()?, "{case}");
            pair.restore(if choice == 2 { id } else { choice })?;
            pair = pair.again(reopen)?;
            let wanted = if choice == 2 {
                vec![id]
            } else {
                vec![id, 3, 6]
            };
            let (changes, _) = pair.listed()?;
            assert!(wanted.iter().all(|id| changes.contains(id)), "{case}");
            for (id, bytes) in [(id, &b"newer"[..]), (3, b"two"), (6, b"added")] {
                if wanted.contains(&id) {
                    assert!(pair.survey()?.contains(&Next::Download(id)), "{case} {id}");
                    let request = pair.request(id)?;
                    pair.complete(&request, bytes)?;
                }
            }
            assert_eq!(pair.read("Show/01.mkv"), Some(b"newer".to_vec()), "{case}");
            if choice == SHOW {
                assert_eq!(pair.read("Show/02.mkv"), Some(b"two".to_vec()), "{case}");
                assert_eq!(pair.read("Show/05.mkv"), Some(b"added".to_vec()), "{case}");
                assert_eq!(pair.survey()?, [], "{case}");
                assert_eq!(pair.listed()?, (vec![], vec![]), "{case}");
            }
        }
    }
    Ok(())
}

/// Once the folder exists again, it gets new versions like every other folder. A file system can
/// give the new folder the inode of the deleted one.
#[test]
fn a_folder_that_exists_again_gets_the_new_version_of_a_deleted_file() -> io::Result<()> {
    for (moved, reused) in [(false, false), (false, true), (true, false), (true, true)] {
        for reopen in [false, true] {
            let case = format!("{moved} {reused} {reopen}");
            let mut pair = synced()?;
            for path in ["Show/01.mkv", "Show/02.mkv"] {
                pair.delete(path)?;
            }
            let (show, old) = (pair.local.join("Show"), pair.private("old"));
            fs::rename(&show, &old)?;
            pair.survey()?;
            let mut files = FILES.to_vec();
            files[0].3 = b"newer";
            let mut path = "Show/01.mkv";
            if moved {
                files[0].1 = OTHER;
                path = "Other/01.mkv";
                if reused {
                    let inode = pair.inode("Other/03.mkv")?;
                    pair = pair.reuse(2, inode)?;
                }
            } else if reused {
                fs::rename(&old, &show)?;
            } else {
                fs::create_dir(&show)?;
            }
            pair.catalog = library(&files)?;
            let mut pair = pair.again(reopen)?;
            assert_eq!(pair.listed()?, (vec![2], vec![3]), "{case}");
            if reused && !moved {
                assert_eq!(pair.survey()?, [], "{case}");
            }
            pair.arrives(2, b"newer")?;
            assert_eq!(pair.read(path), Some(b"newer".to_vec()), "{case}");
            assert_eq!(pair.survey()?, [], "{case}");
            assert_eq!(pair.listed()?, (vec![], vec![3]), "{case}");
        }
    }
    Ok(())
}

/// The user kept this file elsewhere, so it was not deleted.
#[test]
fn a_file_moved_out_of_a_deleted_folder_is_no_download() -> io::Result<()> {
    for bytes in [&b"one"[..], b"newer"] {
        let mut pair = synced()?;
        fs::rename(
            pair.local.join("Show/01.mkv"),
            pair.local.join("Other/kept"),
        )?;
        pair.delete("Show")?;
        let mut files = FILES;
        files[0].3 = bytes;
        pair.catalog = library(&files)?;
        pair.reread()?;
        let plan = pair.profile.plan(&pair.catalog, "films")?;
        let found = plan.iter().find(|item| item.remote == Some(2));
        assert_eq!(found.map(|item| item.action), Some(Action::Conflict));
        assert_eq!(pair.read("Other/kept"), Some(b"one".to_vec()));
    }
    Ok(())
}

#[test]
fn a_restored_folder_never_gets_the_records_of_a_deleted_one() -> io::Result<()> {
    let mut pair = synced()?;
    let old = pair.inode("Show")?;
    for path in ["Show/01.mkv", "Show/02.mkv"] {
        pair.delete(path)?;
    }
    let spare = pair.private("spare");
    fs::rename(pair.local.join("Show"), &spare)?;
    pair.survey()?;
    pair.restore(2)?;
    crate::folders::REUSED.set(Some(spare.clone()));
    pair.arrives(2, b"one")?;
    assert!(crate::folders::REUSED.take().is_none() && !spare.try_exists()?);
    assert_ne!(pair.inode("Show")?, old);
    let mut pair = pair.reopen()?;
    assert_eq!(pair.survey()?, []);
    assert_eq!(pair.listed()?, (vec![], vec![3]));
    Ok(())
}

#[test]
fn a_new_folder_downloads_next_to_a_deleted_one() -> io::Result<()> {
    let mut pair = Pair::new(&[])?;
    pair.catalog = library(&FILES[..2])?;
    pair.arrives_all(&FILES[..2])?;
    pair.delete("Show")?;
    pair.catalog = library(&FILES)?;
    assert_eq!(pair.listed()?, (vec![5, OTHER, 4], vec![2, 3]));
    pair.arrives_all(&FILES[2..])?;
    assert_eq!(pair.listed()?, (vec![], vec![2, 3]));
    Ok(())
}

#[test]
fn a_cancelled_file_in_a_deleted_folder_returns_with_a_restore() -> io::Result<()> {
    let mut pair = synced()?;
    let mut files = FILES.to_vec();
    files.push((6, SHOW, "05.mkv", b"added"));
    pair.catalog = library(&files)?;
    let request = pair.request(6)?;
    let source = pair.source()?;
    let profile = &mut pair.profile;
    profile.cancel(7, &request, || Ok(source.clone()), |_| Ok(()))?;
    pair.delete("Show")?;
    assert_eq!(pair.survey()?, []);
    assert_eq!(pair.listed()?, (vec![], vec![2, 3, 6]));
    pair.restore(6)?;
    pair.arrives(6, b"added")?;
    assert_eq!(pair.read("Show/05.mkv"), Some(b"added".to_vec()));
    assert_eq!(pair.listed()?, (vec![], vec![2, 3]));
    Ok(())
}

impl Pair {
    fn cancel(&mut self, id: u64) -> io::Result<()> {
        let request = self.request(id)?;
        let source = self.source()?;
        let profile = &mut self.profile;
        profile.cancel(7, &request, || Ok(source), |_| Ok(()))?;
        Ok(())
    }
}

#[test]
fn a_cancelled_restore_can_start_again() -> io::Result<()> {
    for (renewed, reopen) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("{renewed} {reopen}");
        let mut pair = synced()?;
        pair.delete("Show")?;
        let mut files = FILES.to_vec();
        files.push((6, SHOW, "05.mkv", b"added"));
        pair.catalog = library(&files)?;
        pair.restore(6)?;
        assert_eq!(pair.survey()?, [Next::Download(6)], "{case}");
        pair.cancel(6)?;
        assert!(pair.local.join("Show").try_exists()?, "{case}");
        if renewed {
            files[4].0 = 60;
            pair.catalog = library(&files)?;
        }
        let id = files[4].0;
        pair = pair.again(reopen)?;
        for _ in 0..2 {
            assert_eq!(pair.survey()?, [], "{case}");
            assert_eq!(pair.listed()?, (vec![], vec![2, 3, id]), "{case}");
        }
        pair.restore(id)?;
        pair = pair.again(reopen)?;
        assert_eq!(pair.listed()?, (vec![id], vec![2, 3]), "{case}");
        pair.arrives(id, b"added")?;
        assert_eq!(pair.read("Show/05.mkv"), Some(b"added".to_vec()), "{case}");
        assert_eq!(pair.listed()?, (vec![], vec![2, 3]), "{case}");
    }
    Ok(())
}

fn queued_update() -> io::Result<Pair> {
    let mut pair = synced()?;
    let mut files = FILES;
    files[3].3 = b"newer";
    pair.catalog = library(&files)?;
    assert_eq!(pair.survey()?, [Next::Download(5)]);
    Ok(pair)
}

#[test]
fn cancelling_a_queued_update_keeps_the_earlier_bytes_until_restore() -> io::Result<()> {
    let mut pair = queued_update()?;
    let source = pair.source()?;
    pair.profile.cancel_queued_download(&source, "films", 5)?;
    let mut pair = pair.reopen()?;
    assert_eq!(pair.survey()?, []);
    assert_eq!(pair.read("04.mkv"), Some(b"four".to_vec()));
    assert_eq!(pair.listed()?, (vec![], vec![5]));
    let plan = pair.profile.plan(&pair.catalog, "films")?;
    assert_eq!(plan[0].action, Action::CancelledUpdate);
    pair.restore(5)?;
    pair.arrives(5, b"newer")?;
    assert_eq!(pair.read("04.mkv"), Some(b"newer".to_vec()));
    assert_eq!(pair.listed()?, (vec![], vec![]));
    Ok(())
}

#[test]
fn a_queued_cancellation_only_applies_to_the_selected_version() -> io::Result<()> {
    let mut pair = queued_update()?;
    let source = pair.source()?;
    pair.profile.cancel_queued_download(&source, "films", 5)?;
    assert_eq!(pair.survey()?, []);
    let mut files = FILES;
    files[3].3 = b"other";
    pair.catalog = library(&files)?;
    pair.arrives(5, b"other")?;
    assert_eq!(pair.read("04.mkv"), Some(b"other".to_vec()));
    Ok(())
}

#[test]
fn a_queued_update_that_reverted_cannot_be_cancelled() -> io::Result<()> {
    let mut pair = queued_update()?;
    pair.catalog = library(&FILES)?;
    let source = pair.source()?;
    assert!(
        pair.profile
            .cancel_queued_download(&source, "films", 5)
            .is_err()
    );
    assert_eq!(pair.listed()?, (vec![], vec![]));
    assert_eq!(pair.read("04.mkv"), Some(b"four".to_vec()));
    Ok(())
}

#[test]
fn a_queued_cancellation_cannot_take_over_a_pending_download() -> io::Result<()> {
    let mut pair = queued_update()?;
    let source = pair.source()?;
    let request = pair.request(5)?;
    assert!(
        pair.profile
            .cancel_queued_download(&source, "films", 5)
            .is_err()
    );
    let mut pair = pair.reopen()?;
    assert_eq!(pair.survey()?, [Next::Resume(request.clone())]);
    pair.complete(&request, b"newer")?;
    assert_eq!(pair.read("04.mkv"), Some(b"newer".to_vec()));
    Ok(())
}

#[test]
fn cancelling_a_queued_restore_leaves_the_file_available_to_restore() -> io::Result<()> {
    let mut pair = synced()?;
    pair.delete("04.mkv")?;
    pair.survey()?;
    pair.restore(5)?;
    assert_eq!(pair.survey()?, [Next::Download(5)]);
    let source = pair.source()?;
    pair.profile.cancel_queued_download(&source, "films", 5)?;
    let mut pair = pair.reopen()?;
    assert_eq!(pair.survey()?, []);
    assert!(!pair.local.join("04.mkv").try_exists()?);
    assert_eq!(pair.listed()?, (vec![], vec![5]));
    pair.restore(5)?;
    pair.arrives(5, b"four")?;
    assert_eq!(pair.read("04.mkv"), Some(b"four".to_vec()));
    Ok(())
}

#[test]
fn a_cancelled_update_returns_with_a_restore() -> io::Result<()> {
    for (deleted, reopen) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut pair = synced()?;
        let mut files = FILES;
        files[3].3 = b"newer";
        pair.catalog = library(&files)?;
        pair.cancel(5)?;
        assert_eq!(pair.listed()?, (vec![], vec![5]));
        let plan = pair.profile.plan(&pair.catalog, "films")?;
        assert_eq!(plan[0].action, Action::CancelledUpdate);
        if deleted {
            pair.delete("04.mkv")?;
        }
        pair = pair.again(reopen)?;
        assert_eq!(pair.survey()?, []);
        let source = pair.source()?;
        let survey = pair
            .profile
            .survey(7, "films", &source, || Ok(source.clone()), |_| Ok(()))?;
        assert!(survey.next.is_empty());
        let tally = survey.tally.expect("a complete comparison");
        assert_eq!(
            (tally.total, tally.deleted, tally.blocked),
            if deleted { (3, 1, 0) } else { (4, 0, 1) }
        );
        assert!(tally.missing.is_empty());
        if !deleted {
            assert_eq!(pair.read("04.mkv"), Some(b"four".to_vec()));
        }
        assert_eq!(pair.listed()?, (vec![], vec![5]));
        pair.restore(5)?;
        pair = pair.again(reopen)?;
        assert_eq!(pair.listed()?, (vec![5], vec![]));
        pair.survey()?;
        pair.arrives(5, b"newer")?;
        assert_eq!(pair.read("04.mkv"), Some(b"newer".to_vec()));
        assert_eq!(pair.listed()?, (vec![], vec![]));
    }
    Ok(())
}

#[test]
fn a_cancelled_explicit_update_can_resume_automatically_after_restore() -> io::Result<()> {
    let mut pair = synced()?;
    let mut files = FILES;
    files[3].3 = b"newer";
    pair.catalog = library(&files)?;
    pair.cancel(5)?;
    let source = pair.source()?;
    let profile = &mut pair.profile;
    let op = profile.prepare_local(&source, profile.revision, "films", 5, &nonce()?, |_| Ok(()))?;
    assert!(!op.automatic());
    assert_eq!(pair.listed()?, (vec![5], vec![]));
    pair.profile.cancel(7, &op.id, || Ok(source), |_| Ok(()))?;
    pair.restore(5)?;
    assert_eq!(pair.survey()?, [Next::Download(5)]);
    let request = pair.request(5)?;
    assert!(pair.profile.operation(7, &request)?.automatic());
    pair.complete(&request, b"newer")?;
    assert_eq!(pair.read("04.mkv"), Some(b"newer".to_vec()));
    Ok(())
}

#[test]
fn a_cancel_after_rollback_follows_the_new_id() -> io::Result<()> {
    replaced_update(true, 6, 6)?;
    replaced_update(true, 6, 7)?;
    replaced_update(true, 1, 7)
}

#[test]
fn a_rollback_after_cancel_follows_the_new_id() -> io::Result<()> {
    replaced_update(false, 6, 6)?;
    replaced_update(false, 6, 7)?;
    replaced_update(false, 1, 7)
}

fn replaced_update(cancel_last: bool, next: u64, listed: u64) -> io::Result<()> {
    let mut pair = synced()?;
    let mut files = FILES;
    files[3].3 = b"newer";
    for (id, cancel) in [(5, !cancel_last), (next, cancel_last)] {
        files[3].0 = id;
        pair.catalog = library(&files)?;
        let request = if id == next {
            // The first cancellation or rollback still holds the update back.
            assert_eq!(pair.survey()?, []);
            let source = pair.source()?;
            let revision = pair.profile.revision;
            let profile = &mut pair.profile;
            let op =
                profile.prepare_local(&source, revision, "films", id, &nonce()?, |_| Ok(()))?;
            assert!(!op.automatic());
            op.id
        } else {
            assert_eq!(pair.survey()?, [Next::Download(id)]);
            let request = pair.request(id)?;
            assert!(pair.profile.operation(7, &request)?.automatic());
            request
        };
        let source = pair.source()?;
        let read = || Ok(source.clone());
        if cancel {
            pair.profile.cancel(7, &request, read, |_| Ok(()))?;
        } else {
            let fetched = pair.fetch(&request, b"newer")?;
            let now = SystemTime::now();
            let profile = &mut pair.profile;
            profile.finish_fetch(fetched, now, |_| Ok(()))?;
            profile.advance(7, &request, Goal::Verify, now, read, |_| Ok(()))?;
            let stop = |at| match at {
                Boundary::Backup => Err(io::Error::other("interrupted")),
                _ => Ok(()),
            };
            let error = profile.advance(7, &request, Goal::Commit, now, read, stop);
            assert_eq!(error.unwrap_err().to_string(), "interrupted");
            profile.rollback(7, &request, |_| Ok(()))?;
        }
    }
    files[3].0 = listed;
    pair.catalog = library(&files)?;
    for reopen in [false, true] {
        pair = pair.again(reopen)?;
        assert_eq!(pair.reread()?, []);
        assert_eq!(pair.read("04.mkv"), Some(b"four".to_vec()));
        let case = format!("{next} {listed} {reopen}");
        if cancel_last {
            assert_eq!(pair.listed()?, (vec![], vec![listed]), "{case}");
        } else {
            assert_eq!(pair.listed()?, (vec![listed], vec![]), "{case}");
            let plan = pair.profile.plan(&pair.catalog, "films")?;
            assert_eq!(plan[0].action, Action::Download, "{case}");
        }
    }
    if cancel_last {
        pair.restore(listed)?;
        pair.arrives(listed, b"newer")?;
        assert_eq!(pair.read("04.mkv"), Some(b"newer".to_vec()));
    } else {
        assert!(pair.restore(listed).is_err());
    }
    Ok(())
}

#[test]
fn a_cancelled_update_does_not_hide_edits_or_later_versions() -> io::Result<()> {
    for edited in [false, true] {
        let mut pair = synced()?;
        let mut files = FILES;
        files[3].3 = b"newer";
        pair.catalog = library(&files)?;
        pair.cancel(5)?;
        if edited {
            fs::write(pair.local.join("04.mkv"), b"mine")?;
            assert_eq!(pair.reread()?, []);
            let plan = pair.profile.plan(&pair.catalog, "films")?;
            assert_eq!(plan[0].action, Action::Conflict);
            assert!(pair.restore(5).is_err());
            assert_eq!(pair.read("04.mkv"), Some(b"mine".to_vec()));
        } else {
            files[3].3 = b"later";
            pair.catalog = library(&files)?;
            assert_eq!(pair.listed()?, (vec![5], vec![]));
            pair.arrives(5, b"later")?;
            assert_eq!(pair.read("04.mkv"), Some(b"later".to_vec()));
        }
    }
    Ok(())
}

#[test]
fn a_missing_folder_is_a_download_only_with_a_file_that_downloads() -> io::Result<()> {
    let mut pair = Pair::new(&[])?;
    pair.catalog = library(&FILES[2..])?;
    assert_eq!(pair.listed()?, (vec![5, OTHER, 4], vec![]));
    pair.arrives_all(&FILES[2..])?;
    assert_eq!(pair.listed()?, (vec![], vec![]));

    let mut pair = synced()?;
    fs::rename(pair.local.join("Show/01.mkv"), pair.local.join("kept"))?;
    pair.delete("Show")?;
    pair.catalog = library(&[FILES[0], FILES[2], FILES[3]])?;
    pair.reread()?;
    assert_eq!(pair.listed()?, (vec![2], vec![]));
    Ok(())
}

#[test]
fn a_new_folder_inside_a_deleted_one_stays_deleted() -> io::Result<()> {
    let mut pair = synced()?;
    pair.delete("Show")?;
    let mut entries: Vec<_> = [(SHOW, 0, "Show"), (92, SHOW, "Season"), (OTHER, 0, "Other")]
        .map(|(id, parent, name)| (id, parent, name, None))
        .to_vec();
    entries.extend(FILES.map(|(id, parent, name, bytes)| (id, parent, name, Some(bytes))));
    entries.push((6, 92, "05.mkv", Some(b"added")));
    let entries = entries.into_iter().map(|(id, parent, name, bytes)| Entry {
        id: FileId::new(id),
        parent: FileId::new(parent),
        name: name.into(),
        directory: bytes.is_none(),
        version: bytes.map(Version::of),
    });
    pair.catalog = Catalog::new(7, entries)?.with_complete_trees(&[FileId::ROOT])?;
    assert_eq!(pair.survey()?, []);
    assert_eq!(pair.listed()?, (vec![], vec![2, 3, 6]));
    pair.restore(6)?;
    pair.arrives(6, b"added")?;
    assert_eq!(pair.read("Show/Season/05.mkv"), Some(b"added".to_vec()));
    Ok(())
}

#[test]
fn a_cancelled_file_requested_by_hand_is_a_download() -> io::Result<()> {
    let mut pair = synced()?;
    let mut files = FILES.to_vec();
    files.push((6, SHOW, "05.mkv", b"added"));
    pair.catalog = library(&files)?;
    pair.cancel(6)?;
    assert_eq!(pair.listed()?, (vec![], vec![6]));
    let (source, revision) = (pair.source()?, pair.profile.revision);
    let profile = &mut pair.profile;
    profile.prepare_local(&source, revision, "films", 6, &nonce()?, |_| Ok(()))?;
    assert_eq!(pair.listed()?, (vec![6], vec![]));
    Ok(())
}

impl Pair {
    /// Let put.io refuse this request at the first moment when it may start. Return its attempts.
    fn refused(&mut self, request: &str) -> io::Result<u8> {
        let read = || Source::new(self.catalog.clone(), Default::default());
        let retry = self.profile.operation(7, request)?.retry;
        let now = retry.map_or_else(SystemTime::now, |retry| retry.after);
        let Started::Fetch(fetch) = self
            .profile
            .start_fetch(7, request, now, read, |_| Ok(()))?
        else {
            panic!("nothing to fetch");
        };
        let fetched = fetch.run(|| false, |_, _, _| Err(Refusal::Missing.into()));
        assert!(self.profile.finish_fetch(fetched, now, |_| Ok(())).is_err());
        let retry = self.profile.operation(7, request)?.retry;
        Ok(retry.map_or(0, |retry| retry.attempts))
    }

    /// The files that a survey offers, and why the others wait.
    fn waiting(&mut self) -> io::Result<(Vec<Next>, Vec<String>)> {
        let source = Source::new(self.catalog.clone(), Default::default())?;
        let read = || Source::new(self.catalog.clone(), Default::default());
        let survey = self.profile.survey(7, "films", &source, read, |_| Ok(()))?;
        let stuck = survey.stuck.into_iter().map(|(_, error)| error.to_string());
        Ok((survey.next.into(), stuck.collect()))
    }
}

#[test]
fn a_restored_file_that_put_io_refuses_waits_until_the_user_asks_again() -> io::Result<()> {
    const WHY: &str = "put.io no longer has this file.";
    let mut pair = Pair::new(&[])?;
    pair.catalog = library(&FILES[..1])?;
    let request = pair.request(2)?;
    assert_eq!(pair.refused(&request)?, 1);
    pair.complete(&request, b"one")?;
    pair.delete("Show/01.mkv")?;
    assert_eq!(pair.survey()?, []);
    let key = pair.profile.operation(7, &request)?.pair_key()?;
    let removed = pair.profile.journal.last_download(&key, 2);
    let removed = removed.expect("a record");
    assert!(matches!(removed.outcome, Outcome::Removed(_)));
    assert_eq!((removed.lost, removed.retry), (0, None));

    pair.restore(2)?;
    let path = pair.private("runtime.sqlite");
    rusqlite::Connection::open(path)
        .and_then(|db| db.execute_batch("PRAGMA user_version=6"))
        .expect("the version of restore");
    pair = pair.reopen()?;
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    let request = pair.request(2)?;
    for attempt in 1..=3 {
        assert_eq!(pair.refused(&request)?, attempt);
        pair = pair.reopen()?;
        assert_eq!(pair.waiting()?, (vec![], vec![WHY.into()]));
    }
    let next = Next::Resume(request.clone());
    pair.restore(2)?;
    assert_eq!(pair.waiting()?, (vec![next], vec![]));
    for attempt in 1..=3 {
        assert_eq!(pair.refused(&request)?, attempt);
    }

    pair.catalog = library(&[(12, SHOW, "01.mkv", b"one")])?;
    let mut offered = Vec::new();
    for _ in 0..4 {
        offered = pair.survey()?;
    }
    assert_eq!(offered, [Next::Download(12)]);
    let request = pair.request(12)?;
    assert_eq!(pair.profile.operation(7, &request)?.retry, None);
    pair.complete(&request, b"one")?;
    assert_eq!(pair.read("Show/01.mkv").as_deref(), Some(&b"one"[..]));
    assert_eq!(pair.waiting()?, (vec![], vec![]));
    Ok(())
}

#[test]
fn a_file_that_waits_for_retry_is_not_listed_as_deleted() -> io::Result<()> {
    const WHY: &str = "put.io no longer has this file.";
    for (cancelled, reopen) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("{cancelled} {reopen}");
        let mut pair = synced()?;
        let mut files = FILES.to_vec();
        files.push((6, SHOW, "05.mkv", b"added"));
        pair.catalog = library(&files)?;
        if cancelled {
            pair.cancel(6)?;
            pair.restore(6)?;
        }
        let request = pair.request(6)?;
        for attempt in 1..=3 {
            assert_eq!(pair.refused(&request)?, attempt, "{case}");
        }
        pair = pair.again(reopen)?;
        for _ in 0..2 {
            assert_eq!(pair.waiting()?, (vec![], vec![WHY.into()]), "{case}");
            assert_eq!(pair.listed()?, (vec![6], vec![]), "{case}");
        }
        assert!(!pair.local.join("Show/05.mkv").try_exists()?, "{case}");

        pair.profile.retry_downloads(7, "films")?;
        let next = Next::Resume(request.clone());
        assert_eq!(pair.waiting()?, (vec![next], vec![]), "{case}");
        for attempt in 1..=3 {
            assert_eq!(pair.refused(&request)?, attempt, "{case}");
        }
        let source = pair.source()?;
        let profile = &mut pair.profile;
        profile.cancel(7, &request, || Ok(source), |_| Ok(()))?;
        pair = pair.again(reopen)?;
        assert_eq!(pair.waiting()?, (vec![], vec![]), "{case}");
        assert_eq!(pair.listed()?, (vec![], vec![6]), "{case}");

        pair.restore(6)?;
        let request = pair.request(6)?;
        for attempt in 1..=3 {
            assert_eq!(pair.refused(&request)?, attempt, "{case}");
        }
        pair.profile.retry_downloads(7, "films")?;
        pair.complete(&request, b"added")?;
        assert_eq!(pair.read("Show/05.mkv"), Some(b"added".to_vec()), "{case}");
        assert_eq!(pair.listed()?, (vec![], vec![]), "{case}");
    }
    Ok(())
}

#[test]
fn a_cancelled_version_stays_away_when_its_folder_is_made_again() -> io::Result<()> {
    for reopen in [false, true] {
        let mut pair = synced()?;
        let mut files = FILES;
        files[0].3 = b"newer";
        pair.catalog = library(&files)?;
        pair.cancel(2)?;
        fs::rename(pair.local.join("Show"), pair.private("old"))?;
        assert_eq!(pair.survey()?, []);
        fs::create_dir(pair.local.join("Show"))?;
        pair = pair.again(reopen)?;
        for _ in 0..2 {
            assert_eq!(pair.survey()?, [], "{reopen}");
            assert_eq!(pair.listed()?, (vec![], vec![2, 3]), "{reopen}");
        }
        files[0].3 = b"newest";
        pair.catalog = library(&files)?;
        pair.arrives(2, b"newest")?;
        assert_eq!(pair.read("Show/01.mkv"), Some(b"newest".to_vec()));
    }
    Ok(())
}

#[test]
fn a_running_download_in_a_deleted_folder_is_not_listed_as_deleted() -> io::Result<()> {
    for id in [2, 6] {
        let mut pair = synced()?;
        let mut files = FILES.to_vec();
        files[0].3 = b"newer";
        files.push((6, SHOW, "05.mkv", b"added"));
        pair.catalog = library(&files)?;
        let request = pair.request(id)?;
        let fetched = pair.fetch(&request, if id == 2 { b"newer" } else { b"added" })?;
        pair.delete("Show")?;
        let (changes, deleted) = pair.listed()?;
        assert!(changes.contains(&id), "{id} {changes:?}");
        assert!(!deleted.contains(&id), "{id} {deleted:?}");
        drop(fetched);
    }
    Ok(())
}
