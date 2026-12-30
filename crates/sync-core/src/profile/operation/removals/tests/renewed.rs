//! put.io gives an overwritten file a new ID.

use super::super::super::Change;
use super::*;
use crate::folders::PlanItem;
use crate::planner::{Action, Side};
use crate::profile::journal::scope;

type Listed = (u64, &'static str, &'static [u8]);

pub(super) fn entry(id: u64, parent: u64, name: &str, bytes: Option<&[u8]>) -> Entry {
    Entry {
        id: FileId::new(id),
        parent: FileId::new(parent),
        name: name.into(),
        directory: bytes.is_none(),
        version: bytes.map(Version::of),
    }
}

pub(super) fn complete(entries: impl IntoIterator<Item = Entry>) -> io::Result<Catalog> {
    Catalog::new(7, entries)?.with_complete_trees(&[FileId::ROOT])
}

/// The files of `Shows/Old`, with these IDs for both folders.
fn folder(ids: [u64; 2], files: &[Listed]) -> io::Result<Catalog> {
    let folders = [
        entry(ids[0], 0, "Shows", None),
        entry(ids[1], ids[0], "Old", None),
    ];
    let files = files.iter();
    let files = files.map(|&(id, name, bytes)| entry(id, ids[1], name, Some(bytes)));
    complete(folders.into_iter().chain(files))
}

impl Pair {
    /// A folder pair that downloaded everything that this catalog lists.
    fn holding(catalog: Catalog, files: &[Listed]) -> io::Result<Self> {
        let mut pair = Pair::new(&[])?;
        pair.catalog = catalog;
        pair.catch_up(files)?;
        Ok(pair)
    }

    pub fn again(self, reopen: bool) -> io::Result<Self> {
        if reopen { self.reopen() } else { Ok(self) }
    }

    /// Download until nothing is left, and return the put.io ID of each finished download.
    fn catch_up(&mut self, files: &[Listed]) -> io::Result<Vec<u64>> {
        let mut finished = Vec::new();
        for _ in 0..4 {
            for next in self.survey()? {
                let request = match next {
                    Next::Download(id) => self.request(id)?,
                    Next::Resume(request) => request,
                };
                let id = self.profile.operation(7, &request)?.mapping.id;
                let file = files.iter().find(|file| file.0 == id).expect("a file");
                let outcome = self.complete(&request, file.2)?;
                assert!(matches!(outcome, Outcome::Committed(_)), "{outcome:?}");
                finished.push(id);
            }
            self.profile.reads.wait_idle();
        }
        self.profile.journal.audit()?;
        Ok(finished)
    }

    fn plan(&self) -> io::Result<Vec<PlanItem>> {
        self.profile.plan(&self.catalog, "films")?;
        self.profile.reads.wait_idle();
        self.profile.plan(&self.catalog, "films")
    }

    /// The put.io ID of the latest request.
    fn last(&self) -> io::Result<u64> {
        let latest = self.profile.latest(7)?;
        Ok(latest.expect("a request").mapping.id)
    }

    fn found(&self, folder: &str) -> io::Result<Vec<(String, Vec<u8>)>> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(self.local.join(folder))? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(".putio-sync") {
                found.push((name, std::fs::read(entry.path())?));
            }
        }
        found.sort();
        Ok(found)
    }
}

fn holds(name: &str, bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    vec![(name.into(), bytes.to_vec())]
}

fn item(path: &str, id: u64, action: Action) -> PlanItem {
    PlanItem {
        path: path.into(),
        remote: Some(id),
        action,
    }
}

const OLD: Listed = (2, "a", b"old");
const NEW: Listed = (3, "a", b"new");

fn synced() -> io::Result<Pair> {
    Pair::holding(listing(&[OLD])?, &[OLD])
}

#[test]
fn queued_cancellation_records_one_decision_without_creating_parents() -> io::Result<()> {
    let mut pair = Pair::new(&[])?;
    pair.catalog = folder([90, 91], &[OLD])?;
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    let source = pair.source()?;
    let before = pair.profile.runtime()?.0;
    pair.profile.cancel_queued_download(&source, "films", 2)?;
    assert_eq!(pair.profile.runtime()?.0, before + 1);
    let op = pair.profile.latest(7)?.expect("cancelled download");
    assert_eq!(op.outcome, Outcome::Cancelled);
    assert_eq!(op.local_path(), PathBuf::from("Shows/Old/a"));
    assert_eq!(op.version(), Version::of(b"old"));
    assert_eq!(op.reserved(), 0);
    assert!(!pair.local.join("Shows").try_exists()?);

    let mut pair = pair.reopen()?;
    pair.catalog = folder([92, 93], &[(3, "a", b"old")])?;
    assert!(pair.survey()?.is_empty());
    pair.restore(3)?;
    assert_eq!(pair.survey()?, [Next::Download(3)]);
    let source = pair.source()?;
    pair.profile.cancel_queued_download(&source, "films", 3)?;
    let mut pair = pair.reopen()?;
    assert!(pair.survey()?.is_empty());
    assert!(!pair.local.join("Shows").try_exists()?);
    pair.catalog = folder([92, 93], &[NEW])?;
    assert_eq!(pair.survey()?, [Next::Download(3)]);
    Ok(())
}

#[test]
fn a_final_queued_cancellation_survives_a_directory_sync_error() -> io::Result<()> {
    use crate::profile::journal::tests::directory_sync::{fail, failed};

    let mut pair = Pair::new(&[OLD])?;
    let source = pair.source()?;
    let result = fail(|| pair.profile.cancel_queued_download(&source, "films", 2));
    assert!(failed(&result.unwrap_err()));
    assert_eq!(pair.profile.journal.audit()?, (0, vec![Outcome::Cancelled]));
    assert!(pair.survey()?.is_empty());
    assert!(pair.reopen()?.survey()?.is_empty());
    Ok(())
}

fn interrupt_cancel(mut pair: Pair, request: &str) -> io::Result<Pair> {
    let source = pair.source()?;
    let crash = |at| match at {
        Boundary::CleanupPending => Err(io::Error::other("crash")),
        _ => Ok(()),
    };
    let cancelled = pair.profile.cancel(7, request, || Ok(source), crash);
    assert_eq!(cancelled.unwrap_err().to_string(), "crash");
    pair.reopen()
}

#[test]
fn a_crash_while_cancelling_a_started_download_still_cancels_it() -> io::Result<()> {
    let mut pair = Pair::new(&[OLD])?;
    let request = pair.request(2)?;
    let _ = pair.fetch_apart(&request, b"old")?;
    let mut pair = interrupt_cancel(pair, &request)?;
    let before = crate::folders::READS.get();
    assert!(pair.survey()?.is_empty());
    assert_eq!(crate::folders::READS.get(), before);
    assert_eq!(
        pair.profile.operation(7, &request)?.outcome,
        Outcome::Cancelled
    );
    pair.restore(2)?;
    assert_eq!(pair.catch_up(&[OLD])?, [2]);
    assert_eq!(pair.found("")?, holds("a", b"old"));
    Ok(())
}

#[test]
fn an_interrupted_cancellation_holds_its_successor_until_the_stage_is_checked() -> io::Result<()> {
    for folders in [[90, 91], [92, 93]] {
        for bytes in [OLD.2, NEW.2] {
            let mut pair = Pair::new(&[])?;
            pair.catalog = folder([90, 91], &[OLD])?;
            let request = pair.request(2)?;
            let fetched = pair.fetch_apart(&request, OLD.2)?;
            pair.profile
                .finish_fetch(fetched, SystemTime::now(), |_| Ok(()))?;
            let mut pair = interrupt_cancel(pair, &request)?;
            let successor = (3, "a", bytes);
            pair.catalog = folder(folders, &[successor])?;
            // The worker holds the lease but has not returned the stage reading yet.
            let reading = pair.fetch_apart(&request, b"unused")?;
            let survey = pair.survey_once()?;
            assert!(survey.next.is_empty(), "{folders:?}: {survey:?}");
            assert_eq!(survey.tally.unwrap().checking, 1);
            pair.profile
                .finish_fetch(reading, SystemTime::now(), |_| Ok(()))?;
            assert!(pair.survey_once()?.again);
            if bytes == OLD.2 {
                assert!(pair.survey()?.is_empty());
                assert!(!pair.local.join("Shows/Old/a").try_exists()?);
                pair.restore(3)?;
            }
            assert_eq!(pair.catch_up(&[successor])?, [3]);
            assert_eq!(pair.found("Shows/Old")?, holds("a", bytes));
        }
    }
    Ok(())
}

#[test]
fn interrupted_cancel_keeps_unverified_bytes_and_checks_complete_stages_off_thread()
-> io::Result<()> {
    use super::stages::State::{Allocated, Staged, Verified};
    for state in [Allocated, Staged, Verified] {
        for apart in [false, true] {
            let (pair, request, stage) = Pair::stopped(state, apart)?;
            let bytes = std::fs::read(&stage)?;
            let mut pair = interrupt_cancel(pair, &request)?;
            let before = crate::folders::READS.get();
            let survey = pair.survey_apart()?;
            assert!(
                survey.next.is_empty() && survey.stuck.is_empty(),
                "{survey:?}"
            );
            assert_eq!(crate::folders::READS.get(), before, "{state:?}, {apart}");
            assert_eq!(
                pair.profile.operation(7, &request)?.outcome,
                Outcome::Cancelled
            );
            if apart || state == Allocated {
                assert_eq!(std::fs::read(&stage)?, bytes);
            } else {
                assert!(!stage.try_exists()?);
            }
            assert!(!pair.local.join("a").try_exists()?);
        }
    }
    Ok(())
}

#[test]
fn interrupted_cancel_reports_a_changed_stage_until_it_is_safe() -> io::Result<()> {
    let (pair, request, stage) = Pair::stopped(super::stages::State::Verified, false)?;
    let mut pair = interrupt_cancel(pair, &request)?;
    let original = std::fs::read(&stage)?;
    assert!(pair.survey_once()?.undoing);
    let fetched = pair.fetch_apart(&request, b"unused")?;
    // Invalidate the worker's evidence before the owner accepts it. A failed
    // check goes through the scheduler's backoff instead of an immediate retry.
    std::fs::write(&stage, b"mine here")?;
    let checked = pair
        .profile
        .finish_fetch(fetched, SystemTime::now(), |_| Ok(()));
    assert!(checked.is_err());
    for _ in 0..2 {
        let survey = pair.survey_apart()?;
        assert_eq!(survey.stuck.len(), 1, "{survey:?}");
        assert_eq!(survey.stuck[0].0, request);
        assert!(survey.next.is_empty() && !survey.again);
        assert!(matches!(
            pair.profile.operation(7, &request)?.outcome,
            Outcome::CleanupPending { .. }
        ));
        assert_eq!(std::fs::read(&stage)?, b"mine here");
    }
    std::fs::write(&stage, original)?;
    assert!(pair.stuck()?.is_empty());
    assert!(!stage.try_exists()?);
    assert_eq!(
        pair.profile.operation(7, &request)?.outcome,
        Outcome::Cancelled
    );
    Ok(())
}

#[test]
fn interrupted_cancel_leaves_a_replacement_with_identical_bytes_alone() -> io::Result<()> {
    use super::stages::State::{Allocated, Verified};
    use std::fs;
    for state in [Allocated, Verified] {
        for apart in [false, true] {
            let (pair, request, stage) = Pair::stopped(state, apart)?;
            let mut pair = interrupt_cancel(pair, &request)?;
            let original = stage.with_extension("original");
            fs::rename(&stage, &original)?;
            let bytes = fs::read(&original)?;
            fs::write(&stage, &bytes)?;
            let survey = pair.survey_once()?;
            assert_eq!(survey.stuck.len(), 1, "{state:?}, {apart}: {survey:?}");
            assert!(survey.next.is_empty() && !survey.again);
            assert_eq!(fs::read(&stage)?, bytes);
            assert_eq!(fs::read(&original)?, bytes);
            fs::rename(&stage, stage.with_extension("other"))?;
            fs::rename(original, &stage)?;
            let mut pair = pair.reopen()?;
            assert!(pair.stuck()?.is_empty());
            assert_eq!(
                pair.profile.operation(7, &request)?.outcome,
                Outcome::Cancelled
            );
            assert_eq!(fs::read(stage.with_extension("other"))?, bytes);
        }
    }
    Ok(())
}

#[test]
fn queued_cancellation_keeps_the_original_of_an_update() -> io::Result<()> {
    let mut pair = synced()?;
    pair.catalog = listing(&[NEW])?;
    assert_eq!(pair.survey()?, [Next::Download(3)]);
    let source = pair.source()?;
    pair.profile.cancel_queued_download(&source, "films", 3)?;
    let op = pair.profile.latest(7)?.expect("cancelled update");
    assert!(
        matches!(op.change, Change::Replace(old) if old.content.version == Version::of(b"old"))
    );
    let mut pair = pair.reopen()?;
    assert_eq!(pair.found("")?, holds("a", b"old"));
    assert_eq!(pair.plan()?, [item("a", 3, Action::CancelledUpdate)]);
    pair.restore(3)?;
    assert_eq!(pair.catch_up(&[NEW])?, [3]);
    Ok(())
}

#[test]
fn queued_cancellation_respects_a_pending_name_in_a_vanished_folder() -> io::Result<()> {
    let mut pair = Pair::new(&[])?;
    pair.catalog = folder([90, 91], &[OLD])?;
    let request = pair.request(2)?;
    std::fs::remove_dir_all(pair.local.join("Shows"))?;
    pair.catalog = folder([92, 93], &[NEW])?;
    let source = pair.source()?;
    let error = pair
        .profile
        .cancel_queued_download(&source, "films", 3)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(
        pair.profile.operation(7, &request)?.outcome,
        Outcome::Intent
    );
    assert!(!pair.local.join("Shows").try_exists()?);
    Ok(())
}

#[test]
fn queued_cancellation_respects_a_pending_name_in_a_recreated_folder() -> io::Result<()> {
    let mut pair = Pair::new(&[])?;
    pair.catalog = folder([90, 91], &[OLD])?;
    let request = pair.request(2)?;
    // Keep the original directory alive so the replacement cannot reuse its inode.
    let path = pair.local.join("Shows/Old");
    std::fs::rename(&path, pair.local.join("Shows/Previous"))?;
    std::fs::create_dir(&path)?;
    pair.catalog = folder([92, 93], &[NEW])?;
    let source = pair.source()?;
    let before = pair.profile.runtime()?;
    let error = pair
        .profile
        .cancel_queued_download(&source, "films", 3)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(pair.profile.runtime()?, before);
    assert_eq!(
        pair.profile.operation(7, &request)?.outcome,
        Outcome::Intent
    );
    Ok(())
}

#[test]
fn queued_cancellation_refuses_a_pending_request_or_a_new_occupant() -> io::Result<()> {
    let mut pair = Pair::new(&FILES)?;
    let source = pair.source()?;
    let request = pair.request(2)?;
    std::fs::write(pair.local.join("b"), b"user")?;
    let before = pair.profile.runtime()?;
    for id in [2, 3] {
        assert!(
            pair.profile
                .cancel_queued_download(&source, "films", id)
                .is_err()
        );
    }
    assert_eq!(pair.profile.runtime()?, before);
    assert_eq!(
        pair.profile.operation(7, &request)?.outcome,
        Outcome::Intent
    );
    assert_eq!(std::fs::read(pair.local.join("b"))?, b"user");
    Ok(())
}

#[test]
fn a_new_id_with_new_bytes_replaces_the_file() -> io::Result<()> {
    for reopen in [false, true] {
        for gap in [false, true] {
            let mut pair = synced()?;
            if gap {
                pair.catalog = listing(&[])?;
                assert_eq!(pair.catch_up(&[])?, [0; 0]);
                assert_eq!(pair.found("")?, holds("a", b"old"));
                pair = pair.again(reopen)?;
            }
            pair.catalog = listing(&[NEW])?;
            let mut pair = pair.again(reopen)?;
            assert_eq!(pair.plan()?, [item("a", 3, Action::Download)]);
            assert_eq!(pair.survey()?, [Next::Download(3)]);
            let mut pair = pair.again(reopen)?;
            assert_eq!(pair.plan()?, [item("a", 3, Action::Download)]);
            let request = pair.request(3)?;
            pair.complete(&request, b"new")?;
            assert_eq!(pair.found("")?, holds("a", b"new"));
            let backup = pair.private(&format!("{request}.previous"));
            assert_eq!(std::fs::read(backup)?, b"old");
            let mut pair = pair.again(reopen)?;
            assert_eq!(pair.catch_up(&[])?, [0; 0]);
            assert_eq!(pair.plan()?, []);
        }
    }
    Ok(())
}

#[test]
fn a_hint_at_recording_keeps_the_previous_id_until_refresh() -> io::Result<()> {
    for changed in [2, 3] {
        let mut pair = synced()?;
        pair.catalog = listing(&[(3, "a", b"old")])?;
        let source = pair.source()?;
        let heard = std::cell::Cell::new(false);
        let survey = pair.profile.survey_with_pending(
            7,
            "films",
            &source,
            |id| id == changed && heard.get(),
            || Ok(source.clone()),
            |at| {
                if at == Boundary::Recording {
                    heard.set(true);
                }
                Ok(())
            },
        )?;
        assert!(heard.get());
        assert_eq!(pair.last()?, OLD.0);
        assert!(!survey.again && survey.next.is_empty());
        assert_eq!(pair.catch_up(&[])?, [0; 0]);
        assert_eq!(pair.last()?, 3);
    }
    Ok(())
}

#[test]
fn a_new_id_with_the_same_bytes_downloads_nothing() -> io::Result<()> {
    for reopen in [false, true] {
        let mut pair = synced()?;
        pair.catalog = listing(&[(3, "a", b"old")])?;
        assert_eq!(pair.plan()?, []);
        assert_eq!(pair.catch_up(&[])?, [0; 0]);
        let mut pair = pair.again(reopen)?;
        assert_eq!(pair.plan()?, []);
        assert_eq!(pair.found("")?, holds("a", b"old"));
        let newest = (4, "a", &b"newest"[..]);
        pair.catalog = listing(&[newest])?;
        assert_eq!(pair.catch_up(&[newest])?, [4]);
        assert_eq!(pair.found("")?, holds("a", b"newest"));
        pair.catalog = listing(&[(2, "a", b"old")])?;
        assert_eq!(pair.catch_up(&[OLD])?, [2]);
        assert_eq!(pair.found("")?, holds("a", b"old"));
    }
    Ok(())
}

#[test]
fn an_edited_file_is_never_replaced_by_a_new_id() -> io::Result<()> {
    for reopen in [false, true] {
        for (edit, bytes) in [
            (&b"mine"[..], &b"new"[..]),
            (b"mine", b"old"),
            (b"own", b"new"),
            (b"own", b"old"),
        ] {
            let mut pair = synced()?;
            std::fs::write(pair.local.join("a"), edit)?;
            pair.catalog = listing(&[(3, "a", bytes)])?;
            for _ in 0..2 {
                assert_eq!(pair.catch_up(&[])?, [0; 0]);
                assert_eq!(pair.plan()?, [item("a", 3, Action::Conflict)]);
                assert_eq!(pair.found("")?, holds("a", edit));
                pair = pair.again(reopen)?;
            }
        }
    }
    Ok(())
}

#[test]
fn a_deleted_file_returns_only_with_new_bytes() -> io::Result<()> {
    for reopen in [false, true] {
        for noticed in [false, true] {
            let mut pair = synced()?;
            std::fs::remove_file(pair.local.join("a"))?;
            if noticed {
                assert_eq!(pair.catch_up(&[])?, [0; 0]);
            }
            pair.catalog = listing(&[])?;
            assert_eq!(pair.catch_up(&[])?, [0; 0]);
            for file in [(3, "a", &b"old"[..]), (4, "a", b"old"), (4, "b", b"old")] {
                pair.catalog = listing(&[file])?;
                assert_eq!(pair.catch_up(&[])?, [0; 0], "{file:?}");
                pair = pair.again(reopen)?;
                assert_eq!(pair.plan()?, [], "{file:?}");
            }
            for file in [(5, "a", &b"new"[..]), (6, "a", b"old")] {
                pair.catalog = listing(&[file])?;
                assert_eq!(pair.catch_up(&[file])?, [file.0], "{file:?}");
                pair = pair.again(reopen)?;
                assert_eq!(pair.found("")?, holds("a", file.2));
            }
        }
    }
    Ok(())
}

#[test]
fn a_cancelled_version_stays_cancelled_under_a_new_id() -> io::Result<()> {
    for reopen in [false, true] {
        for (held, deleted) in [(false, false), (true, false), (true, true)] {
            let mut pair = if held { synced()? } else { Pair::new(&[])? };
            if deleted {
                std::fs::remove_file(pair.local.join("a"))?;
                pair.catch_up(&[])?;
            }
            pair.catalog = listing(&[NEW])?;
            assert_eq!(pair.survey()?, [Next::Download(3)]);
            let request = pair.request(3)?;
            let source = pair.source()?;
            let profile = &mut pair.profile;
            profile.cancel(7, &request, || Ok(source), |_| Ok(()))?;
            for id in [3, 4, 5] {
                pair.catalog = listing(&[(id, "a", b"new")])?;
                pair = pair.again(reopen)?;
                assert_eq!(pair.catch_up(&[])?, [0; 0], "{id} {held} {deleted}");
            }
            let newest = (6, "a", &b"newest"[..]);
            pair.catalog = listing(&[newest])?;
            assert_eq!(pair.catch_up(&[newest])?, [6]);
            assert_eq!(pair.found("")?, holds("a", b"newest"));
        }
    }
    Ok(())
}

#[test]
fn an_ambiguous_name_is_never_followed() -> io::Result<()> {
    for reopen in [false, true] {
        for (files, downloads) in [
            (vec![OLD, NEW], vec![Next::Download(3)]),
            (vec![NEW, (4, "a", b"newest")], vec![]),
            (vec![NEW, (4, "A", b"newest")], vec![]),
        ] {
            let mut pair = synced()?;
            pair.catalog = listing(&files)?;
            assert_eq!(pair.survey()?, downloads, "{files:?}");
            pair = pair.again(reopen)?;
            assert_eq!(pair.survey()?, downloads, "{files:?}");
            assert_eq!(pair.found("")?, holds("a", b"old"));
            pair.catalog = listing(&[NEW])?;
            assert_eq!(pair.catch_up(&[NEW])?, [3]);
            assert_eq!(pair.found("")?, holds("a", b"new"));
        }
    }
    Ok(())
}

#[test]
fn an_incomplete_listing_is_refused_before_any_id_is_compared() -> io::Result<()> {
    for reopen in [false, true] {
        let mut pair = synced()?;
        let entry = Entry {
            id: FileId::new(3),
            parent: FileId::ROOT,
            name: "a".into(),
            directory: false,
            version: Some(Version::of(b"new")),
        };
        pair.catalog = Catalog::new(7, [entry])?;
        assert!(pair.survey().is_err());
        assert!(pair.plan().is_err());
        pair.catalog = listing(&[OLD])?;
        let mut pair = pair.again(reopen)?;
        assert_eq!(pair.survey()?, []);
        assert_eq!(pair.plan()?, []);
    }
    Ok(())
}

#[test]
fn a_letter_case_variant_keeps_the_local_name() -> io::Result<()> {
    for reopen in [false, true] {
        for (old, new) in [("a", "A"), ("\u{e9}", "e\u{301}")] {
            let old = (2, old, &b"old"[..]);
            let new = (3, new, &b"new"[..]);
            let mut pair = Pair::holding(listing(&[old])?, &[old])?;
            pair.catalog = listing(&[new])?;
            let mut pair = pair.again(reopen)?;
            assert_eq!(pair.catch_up(&[new])?, [3]);
            assert_eq!(pair.found("")?, holds(old.1, b"new"));
            assert_eq!(pair.plan()?, []);
        }
    }
    Ok(())
}

#[test]
fn a_new_id_waits_for_its_checksum() -> io::Result<()> {
    for reopen in [false, true] {
        let mut pair = synced()?;
        let entry = Entry {
            id: FileId::new(3),
            parent: FileId::ROOT,
            name: "a".into(),
            directory: false,
            version: None,
        };
        pair.catalog = Catalog::new(7, [entry])?.with_complete_trees(&[FileId::ROOT])?;
        assert_eq!(pair.catch_up(&[])?, [0; 0]);
        let mut pair = pair.again(reopen)?;
        assert_eq!(pair.plan()?, [item("a", 3, Action::Unlisted)]);
        pair.catalog = listing(&[NEW])?;
        assert_eq!(pair.catch_up(&[NEW])?, [3]);
        assert_eq!(pair.found("")?, holds("a", b"new"));
    }
    Ok(())
}

#[test]
fn a_replaced_folder_keeps_its_files() -> io::Result<()> {
    let old: [Listed; 4] = [
        (2, "changed", b"old"),
        (3, "deleted", b"gone"),
        (4, "mine", b"mine"),
        (5, "same", b"same"),
    ];
    let new: [Listed; 4] = [
        (12, "changed", b"new"),
        (13, "deleted", b"gone"),
        (14, "mine", b"other"),
        (15, "same", b"same"),
    ];
    for reopen in [false, true] {
        for ids in [[80, 81], [90, 81]] {
            let mut pair = Pair::holding(folder([90, 91], &old)?, &old)?;
            let local = pair.local.join("Shows/Old");
            std::fs::remove_file(local.join("deleted"))?;
            assert_eq!(pair.catch_up(&[])?, [0; 0]);
            std::fs::write(local.join("mine"), b"edited")?;
            pair.catalog = listing(&[])?;
            assert_eq!(pair.catch_up(&[])?, [0; 0]);
            pair.catalog = folder(ids, &new)?;
            let mut pair = pair.again(reopen)?;
            assert_eq!(pair.catch_up(&new)?, [12]);
            let mut pair = pair.again(reopen)?;
            let mut expected = holds("changed", b"new");
            expected.extend(holds("mine", b"edited"));
            expected.extend(holds("same", b"same"));
            assert_eq!(pair.found("Shows/Old")?, expected);
            assert_eq!(pair.plan()?, [item("Shows/Old/mine", 14, Action::Conflict)]);
            let next = (25, "same", &b"later"[..]);
            pair.catalog = folder(ids, &[next])?;
            assert_eq!(pair.catch_up(&[next])?, [25]);
        }
    }
    Ok(())
}

#[test]
fn a_file_in_a_folder_with_an_ambiguous_path_is_never_followed() -> io::Result<()> {
    for reopen in [false, true] {
        for twin in [entry(82, 80, "Old", None), entry(82, 0, "Shows", None)] {
            let mut pair = Pair::holding(folder([90, 91], &[OLD])?, &[OLD])?;
            pair.catalog = complete([
                entry(80, 0, "Shows", None),
                entry(81, 80, "Old", None),
                twin,
                entry(3, 81, "a", Some(b"new")),
            ])?;
            pair.survey()?;
            let mut pair = pair.again(reopen)?;
            pair.survey()?;
            assert_eq!(pair.last()?, 2);
            assert_eq!(pair.found("Shows/Old")?, holds("a", b"old"));
            pair.catalog = folder([80, 81], &[NEW])?;
            assert_eq!(pair.catch_up(&[NEW])?, [3]);
            assert_eq!(pair.found("Shows/Old")?, holds("a", b"new"));
        }
    }
    Ok(())
}

/// The original folder can come back after its files got new IDs.
#[test]
fn a_folder_that_returns_with_its_old_id_keeps_updating() -> io::Result<()> {
    const LAST: Listed = (50, "a", b"last");
    for reopen in [false, true] {
        for (bytes, deleted) in [(&b"new"[..], false), (b"old", false), (b"old", true)] {
            let mut pair = Pair::holding(folder([90, 91], &[OLD])?, &[OLD])?;
            let copy = (12, "a", bytes);
            pair.catalog = folder([90, 81], &[copy])?;
            let changed = bytes != b"old";
            let expected = if changed { vec![12] } else { vec![] };
            assert_eq!(pair.catch_up(&[copy])?, expected);
            pair = pair.again(reopen)?;
            if deleted {
                std::fs::remove_file(pair.local.join("Shows/Old/a"))?;
                assert_eq!(pair.catch_up(&[])?, [0; 0]);
                pair = pair.again(reopen)?;
            }
            pair.catalog = folder([90, 91], &[OLD])?;
            let expected = if changed { vec![2] } else { vec![] };
            assert_eq!(pair.catch_up(&[OLD])?, expected);
            pair = pair.again(reopen)?;
            assert_eq!(pair.plan()?, []);
            pair.catalog = folder([90, 91], &[LAST])?;
            assert_eq!(pair.catch_up(&[LAST])?, [50]);
            pair = pair.again(reopen)?;
            assert_eq!(pair.found("Shows/Old")?, holds("a", b"last"));
            assert_eq!(pair.plan()?, []);
        }
    }
    Ok(())
}

#[test]
fn a_deleted_file_stays_deleted_in_a_new_folder_with_an_ambiguous_name() -> io::Result<()> {
    for reopen in [false, true] {
        for ids in [[90, 91], [90, 81], [80, 81]] {
            let mut pair = Pair::holding(folder([90, 91], &[OLD])?, &[OLD])?;
            std::fs::remove_file(pair.local.join("Shows/Old/a"))?;
            assert_eq!(pair.catch_up(&[])?, [0; 0]);
            pair.catalog = folder(ids, &[(3, "a", b"old"), (4, "A", b"old")])?;
            let mut pair = pair.again(reopen)?;
            assert_eq!(pair.catch_up(&[])?, [0; 0], "{ids:?}");
            assert_eq!(pair.found("Shows/Old")?, []);
        }
    }
    Ok(())
}

/// One listing can show the old file and the new one.
#[test]
fn an_unfinished_copy_with_another_name_becomes_the_update() -> io::Result<()> {
    for reopen in [false, true] {
        for running in [false, true] {
            let mut pair = synced()?;
            pair.catalog = listing(&[OLD, NEW])?;
            assert_eq!(pair.survey()?, [Next::Download(3)]);
            let copy = pair.request(3)?;
            assert_eq!(pair.profile.operation(7, &copy)?.mapping.local, "a-3");
            let fetched = running.then(|| pair.fetch(&copy, b"ne")).transpose()?;
            pair.catalog = listing(&[NEW])?;
            if running {
                let source = pair.source()?;
                let read = || Ok(source.clone());
                let survey = pair.profile.survey(7, "films", &source, read, |_| Ok(()))?;
                assert_eq!(survey.outdated, std::slice::from_ref(&copy));
                assert!(survey.next.is_empty(), "{:?}", survey.next);
                assert_eq!(pair.last()?, 3);
                let latest = pair.profile.latest(7)?.expect("a request");
                assert_eq!(latest.id, copy);
            }
            drop(fetched);
            let mut pair = pair.again(reopen)?;
            assert_eq!(pair.catch_up(&[NEW])?, [3]);
            let outcome = pair.profile.operation(7, &copy)?.outcome;
            assert_eq!(outcome, Outcome::Dropped);
            assert_eq!(pair.found("")?, holds("a", b"new"));
            assert_eq!(pair.plan()?, []);
        }
    }
    Ok(())
}

#[test]
fn a_finished_copy_with_another_name_gets_the_later_versions() -> io::Result<()> {
    const LAST: Listed = (50, "a", b"last");
    let both = |copy: &[u8]| {
        let mut both = holds("a", b"old");
        both.extend(holds("a-3", copy));
        both
    };
    for reopen in [false, true] {
        let copied = || -> io::Result<Pair> {
            let mut pair = synced()?;
            pair.catalog = listing(&[OLD, NEW])?;
            assert_eq!(pair.catch_up(&[NEW])?, [3]);
            pair.catalog = listing(&[NEW])?;
            assert_eq!(pair.catch_up(&[])?, [0; 0]);
            assert_eq!(pair.found("")?, both(b"new"));
            pair.again(reopen)
        };
        let mut pair = copied()?;
        for last in [LAST, (51, "a", b"newest")] {
            pair.catalog = listing(&[last])?;
            assert_eq!(pair.catch_up(&[last])?, [last.0]);
            pair = pair.again(reopen)?;
            assert_eq!(pair.found("")?, both(last.2));
        }

        let mut pair = copied()?;
        std::fs::remove_file(pair.local.join("a-3"))?;
        assert_eq!(pair.catch_up(&[])?, [0; 0]);
        pair = pair.again(reopen)?;
        pair.catalog = listing(&[LAST])?;
        assert_eq!(pair.catch_up(&[LAST])?, [50]);
        assert_eq!(pair.found("")?, holds("a", b"last"));

        let mut pair = copied()?;
        pair.catalog = listing(&[OLD, NEW])?;
        assert_eq!(pair.catch_up(&[])?, [0; 0]);
        pair = pair.again(reopen)?;
        pair.catalog = listing(&[LAST])?;
        assert_eq!(pair.catch_up(&[])?, [0; 0]);
        assert_eq!(pair.found("")?, both(b"new"));
    }
    Ok(())
}

#[test]
fn a_file_on_this_computer_wins_over_a_deleted_one() -> io::Result<()> {
    for reopen in [false, true] {
        let mut pair = synced()?;
        std::fs::remove_file(pair.local.join("a"))?;
        assert_eq!(pair.catch_up(&[])?, [0; 0]);
        pair.catalog = listing(&[OLD, NEW])?;
        assert_eq!(pair.catch_up(&[NEW])?, [3]);
        let found = pair.found("")?;
        let last = (50, "a", &b"last"[..]);
        pair.catalog = listing(&[last])?;
        let mut pair = pair.again(reopen)?;
        assert_eq!(pair.catch_up(&[last])?, [50]);
        assert_eq!(pair.found("")?, holds(&found[0].0, b"last"));
    }
    Ok(())
}

/// The new file waits under the name of the deleted one when put.io drops the old file.
#[test]
fn an_unfinished_download_continues_the_record_of_a_deleted_file() -> io::Result<()> {
    for reopen in [false, true] {
        let mut pair = synced()?;
        std::fs::remove_file(pair.local.join("a"))?;
        assert_eq!(pair.catch_up(&[])?, [0; 0]);
        pair.catalog = listing(&[OLD, NEW])?;
        assert_eq!(pair.survey()?, [Next::Download(3)]);
        let request = pair.request(3)?;
        assert_eq!(pair.profile.operation(7, &request)?.mapping.local, "a");
        pair.catalog = listing(&[NEW])?;
        let mut pair = pair.again(reopen)?;
        assert_eq!(pair.catch_up(&[NEW])?, [3]);
        assert_eq!(pair.found("")?, holds("a", b"new"));
        assert_eq!(pair.plan()?, []);
    }
    Ok(())
}

#[test]
fn a_known_file_is_never_the_new_version_of_another() -> io::Result<()> {
    for reopen in [false, true] {
        let other = (5, "b", &b"other"[..]);
        let mut pair = Pair::holding(listing(&[OLD, other])?, &[OLD, other])?;
        pair.catalog = listing(&[(5, "a", b"other")])?;
        assert_eq!(pair.catch_up(&[])?, [0; 0]);
        let mut pair = pair.again(reopen)?;
        assert_eq!(pair.catch_up(&[])?, [0; 0]);
        let mut expected = holds("a", b"old");
        expected.extend(holds("b", b"other"));
        assert_eq!(pair.found("")?, expected);
    }
    Ok(())
}

/// A new ID waits for a running update of the old one.
#[test]
fn a_running_update_keeps_its_record() -> io::Result<()> {
    let mut pair = synced()?;
    pair.catalog = listing(&[(2, "a", b"newer")])?;
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    let update = pair.request(2)?;
    let fetched = pair.fetch(&update, b"ne")?;
    pair.catalog = listing(&[NEW])?;
    assert_eq!(pair.survey()?, []);
    let latest = pair.profile.latest(7)?.expect("a request");
    assert_eq!(latest.id, update);
    drop(fetched);
    let mut pair = pair.reopen()?;
    assert_eq!(pair.catch_up(&[NEW])?, [3]);
    assert_eq!(pair.found("")?, holds("a", b"new"));
    Ok(())
}

/// Somebody who prepares a request by hand relies on the folder record that it names.
#[test]
fn a_request_by_hand_holds_back_new_ids() -> io::Result<()> {
    const HAND: &str = "0123456789abcdef0123456789abcdef";
    let mut pair = synced()?;
    let other = (5, "b", &b"other"[..]);
    pair.catalog = listing(&[OLD, other])?;
    let (source, revision) = (pair.source()?, pair.profile.current()?.0);
    let profile = &mut pair.profile;
    profile.prepare_local(&source, revision, "films", 5, HAND, |_| Ok(()))?;
    pair.catalog = listing(&[NEW, other])?;
    assert_eq!(pair.survey()?, []);
    let latest = pair.profile.latest(7)?.expect("a request");
    assert_eq!(latest.id, HAND);
    let source = pair.source()?;
    let read = || Ok(source.clone());
    pair.profile.cancel(7, HAND, read, |_| Ok(()))?;
    assert_eq!(pair.catch_up(&[NEW])?, [3]);
    Ok(())
}

#[test]
fn a_wrong_record_of_a_new_id_is_refused() -> io::Result<()> {
    let other = (5, "b", &b"other"[..]);
    let mut pair = Pair::holding(listing(&[OLD, other])?, &[OLD, other])?;
    let latest = pair.profile.latest(7)?.expect("a download");
    let key = latest.pair_key()?;
    let known = |pair: &Pair, id| -> io::Result<Operation> {
        let op = pair.profile.journal.download(&key, id)?;
        Ok(op.expect("a download"))
    };
    let (old, second) = (known(&pair, 2)?, known(&pair, 5)?);
    let (file, wrong) = (old.receipt().unwrap(), second.receipt().unwrap());
    let mut right = old.clone();
    right.id = "0123456789abcdef0123456789abcdef".into();
    right.mapping.id = 3;
    right.staging = None;
    right.streamed = false;
    right.change = Change::Rebind {
        from: 2,
        previous: file,
    };
    right.outcome = Outcome::Recovered(file);
    let change = |edit: &dyn Fn(&mut Operation)| {
        let mut op = right.clone();
        edit(&mut op);
        op
    };
    let refused = [
        change(&|op| op.mapping.id = 2),
        change(&|op| op.mapping.id = 5),
        change(&|op| op.mapping.local = "c".into()),
        change(&|op| op.outcome = Outcome::Removed(file)),
        change(&|op| op.identity = b"elsewhere".to_vec()),
        change(&|op| op.directory.root_marker = "elsewhere".into()),
        change(&|op| {
            op.change = Change::Rebind {
                from: 2,
                previous: wrong,
            };
            op.outcome = Outcome::Recovered(wrong);
        }),
        change(&|op| {
            op.change = Change::Rebind {
                from: 9,
                previous: file,
            }
        }),
    ];
    let folder = scope(&right.directory, &right.identity)?;
    let journal = &mut pair.profile.journal;
    for op in refused {
        let known = journal.downloads(&key).expect("downloads");
        assert!(known.check_successor(&op, &folder).is_err(), "{op:?}");
        assert!(journal.follow(vec![op], &[], |_| Ok(())).is_err());
    }
    journal.follow(vec![right], &[], |_| Ok(()))?;
    pair.reopen()?;
    Ok(())
}

#[test]
fn a_record_moves_only_to_a_free_name_with_its_own_file() -> io::Result<()> {
    let other = (5, "b", &b"other"[..]);
    let pair = Pair::holding(listing(&[OLD, other])?, &[OLD, other])?;
    let op = pair.profile.latest(7)?.expect("a download");
    let mut saved = pair.profile.journal.baseline(op.directory, &op.identity)?;
    let (mine, others) = (saved.files[&2], saved.files[&5]);
    let mut mapping = saved.names.get(2).expect("a name").clone();
    mapping.id = 3;
    let mut taken = mapping.clone();
    taken.local = "b".into();
    let mut free = mapping.clone();
    free.local = "c".into();
    let before = saved.clone();
    assert!(!saved.rebind(2, &taken, mine));
    assert_eq!(saved.files, before.files);
    assert_eq!(saved.names.entries(), before.names.entries());
    assert!(saved.rebind(2, &mapping, mine));
    assert_eq!(saved.names.get(2), None);
    assert_eq!(saved.files.get(&3), Some(&mine));
    assert!(saved.rebind(9, &free, others));
    assert_eq!(saved.files.get(&5), Some(&others));
    Ok(())
}

#[test]
fn a_new_id_ends_the_unfinished_download_of_the_old_one() -> io::Result<()> {
    for reopen in [false, true] {
        for held in [false, true] {
            let mut pair = if held { synced()? } else { Pair::new(&[])? };
            pair.catalog = listing(&[(3, "a", b"newer")])?;
            assert_eq!(pair.survey()?, [Next::Download(3)]);
            let old = pair.request(3)?;
            let fetched = pair.fetch(&old, b"ne")?;
            let newest = (4, "a", &b"newest"[..]);
            pair.catalog = listing(&[newest])?;
            let source = pair.source()?;
            let read = || Ok(source.clone());
            let survey = pair.profile.survey(7, "films", &source, read, |_| Ok(()))?;
            assert_eq!(survey.outdated, std::slice::from_ref(&old));
            assert!(survey.next.is_empty(), "{:?}", survey.next);
            drop(fetched);
            let mut pair = pair.again(reopen)?;
            assert_eq!(pair.catch_up(&[newest])?, [4]);
            let outcome = pair.profile.operation(7, &old)?.outcome;
            assert_eq!(outcome, Outcome::Dropped);
            assert_eq!(pair.found("")?, holds("a", b"newest"));
            assert_eq!(pair.plan()?, []);
        }
    }
    Ok(())
}

/// Files that the user deleted download again only after their new IDs are recorded.
#[test]
fn many_new_ids_are_recorded_in_steps() -> io::Result<()> {
    const RECORDS: usize = super::super::RECORDS;
    let names: Vec<_> = (0..RECORDS + 8).map(|at| format!("{at:02}")).collect();
    let files = |first: u64, bytes: &[u8]| {
        let files = names.iter().zip(first..);
        complete(files.map(|(name, id)| entry(id, 0, name, Some(bytes))))
    };
    for deleted in [false, true] {
        let mut pair = Pair::new(&[])?;
        pair.catalog = files(100, b"same")?;
        for next in pair.survey()? {
            let Next::Download(id) = next else { continue };
            let request = pair.request(id)?;
            pair.complete(&request, b"same")?;
        }
        if deleted {
            for name in &names {
                std::fs::remove_file(pair.local.join(name))?;
            }
            for _ in 0..2 {
                pair.survey()?;
            }
        }
        pair.catalog = files(200, if deleted { b"new" } else { b"same" })?;
        let mut found = Vec::new();
        for _ in 0..3 {
            let source = pair.source()?;
            let read = || Ok(source.clone());
            let before = pair.profile.journal.runtime()?.0;
            let survey = pair.profile.survey(7, "films", &source, read, |_| Ok(()))?;
            let recorded = pair.profile.journal.runtime()?.0 - before;
            found.push((recorded as usize, survey.next.len(), survey.again));
            pair = pair.reopen()?;
        }
        let ready = |count| if deleted { count } else { 0 };
        let expected = [
            (RECORDS, ready(RECORDS), true),
            (8, ready(names.len()), true),
            (0, ready(names.len()), false),
        ];
        assert_eq!(found, expected);
    }
    Ok(())
}

/// A name that differs only in letter case holds back one file, and no other.
#[test]
fn a_new_id_with_a_taken_name_holds_back_only_its_file() -> io::Result<()> {
    let old: [Listed; 2] = [(2, "a_", b"old"), (3, "b", b"old")];
    let taken = (12, "A?", &b"other"[..]);
    let new: [Listed; 3] = [taken, (22, "a_", b"new"), (23, "b", b"new")];
    for reopen in [false, true] {
        let mut pair = Pair::holding(folder([90, 91], &old)?, &old)?;
        std::fs::remove_file(pair.local.join("Shows/Old/a_"))?;
        pair.catalog = folder([90, 81], &[taken])?;
        assert_eq!(pair.catch_up(&[taken])?, [12]);
        pair.catalog = folder([90, 81], &new)?;
        let mut pair = pair.again(reopen)?;
        assert_eq!(pair.catch_up(&new)?, [23]);
        let mut expected = holds("A_", b"other");
        expected.extend(holds("b", b"new"));
        assert_eq!(pair.found("Shows/Old")?, expected);
    }
    Ok(())
}

/// A file waits while an old request still has its path. Everything offered can start.
#[test]
fn new_ids_start_only_after_the_old_requests_are_dropped() -> io::Result<()> {
    let files = |first: u64| {
        let files = ["a", "b", "c", "d", "e", "f"].into_iter().zip(first..);
        complete(files.map(|(name, id)| entry(id, 0, name, Some(b"new"))))
    };
    let mut pair = Pair::new(&[])?;
    pair.catalog = files(2)?;
    for id in 2..8 {
        let request = pair.request(id)?;
        drop(pair.fetch(&request, b"n")?);
    }
    pair.catalog = files(12)?;
    for (offered, dropping) in [(4, true), (2, false), (0, false)] {
        let source = pair.source()?;
        let read = || Ok(source.clone());
        let survey = pair.profile.survey(7, "films", &source, read, |_| Ok(()))?;
        assert_eq!((survey.next.len(), survey.dropping), (offered, dropping));
        for next in survey.next {
            let Next::Download(id) = next else {
                panic!("an old request was offered");
            };
            let request = pair.request(id)?;
            pair.complete(&request, b"new")?;
        }
    }
    Ok(())
}

/// Requests that still have to be dropped are never offered, also under another name.
#[test]
fn files_that_fit_are_offered_while_others_are_dropped() -> io::Result<()> {
    let files = |names: [&str; 6]| {
        let files = names.into_iter().zip(2..);
        complete(files.map(|(name, id)| entry(id, 0, name, Some(b"new"))))
    };
    let mut pair = Pair::new(&[])?;
    pair.catalog = files(["a", "b", "c", "d", "e", "f"])?;
    for id in 2..8 {
        pair.request(id)?;
    }
    pair.catalog = files(["u", "v", "w", "x", "y", "z"])?;
    let source = pair.source()?;
    let read = || Ok(source.clone());
    for (offered, dropping) in [(4, true), (6, false)] {
        let survey = pair.profile.survey(7, "films", &source, read, |_| Ok(()))?;
        let fresh = |next: &Next| matches!(next, Next::Download(_));
        assert!(survey.next.iter().all(fresh), "{:?}", survey.next);
        assert_eq!((survey.next.len(), survey.dropping), (offered, dropping));
    }
    Ok(())
}

/// SQLite can save the records and still report an error.
#[test]
fn a_new_id_that_was_saved_with_an_error_is_known() -> io::Result<()> {
    use crate::profile::journal::tests::directory_sync;
    let mut pair = synced()?;
    pair.catalog = listing(&[(3, "a", b"old")])?;
    let error = directory_sync::fail(|| pair.survey()).unwrap_err();
    assert!(directory_sync::failed(&error), "{error}");
    pair.profile.journal.audit()?;
    assert_eq!(pair.last()?, 3);
    let recorded = pair.profile.journal.runtime()?;
    assert_eq!(pair.catch_up(&[])?, [0; 0]);
    assert_eq!(pair.profile.journal.runtime()?, recorded);
    Ok(())
}

/// A stop while new IDs are recorded keeps all of them in their old place, or none.
#[test]
fn a_crash_never_splits_the_move_to_a_new_folder() -> io::Result<()> {
    let old: [Listed; 3] = [(2, "a", b"a"), (3, "b", b"b"), (4, "c", b"c")];
    let new: [Listed; 3] = [(12, "a", b"a"), (13, "b", b"b"), (14, "c", b"c")];
    let mut pair = Pair::holding(folder([90, 91], &old)?, &old)?;
    let before = pair.profile.journal.runtime()?;
    pair.catalog = folder([80, 81], &new)?;
    let source = pair.source()?;
    let read = || Ok(source.clone());
    let crash = |_| Err(io::Error::other("crash"));
    assert!(
        pair.profile
            .survey(7, "films", &source, read, crash)
            .is_err()
    );
    let mut pair = pair.reopen()?;
    assert_eq!(pair.profile.journal.runtime()?, before);
    assert_eq!(pair.catch_up(&[])?, [0; 0]);
    assert_eq!(pair.profile.journal.runtime()?.0, before.0 + 3);
    let pair = pair.reopen()?;
    assert_eq!(pair.plan()?, []);
    Ok(())
}

#[test]
fn a_two_way_folder_pair_reviews_a_new_id() -> io::Result<()> {
    let mut pair = synced()?;
    let films = pair.films().replace("'download'", "'two-way'");
    pair.configure(&films)?;
    pair.catalog = listing(&[NEW])?;
    let mut pair = pair.reopen()?;
    assert!(pair.survey().is_err());
    let expected = [
        item("a", 2, Action::Conflict),
        item("a-3", 3, Action::Download),
    ];
    assert_eq!(pair.plan()?, expected);
    pair.catalog = listing(&[])?;
    let review = Action::ReviewMissing(Side::Remote);
    assert_eq!(pair.plan()?, [item("a", 2, review)]);
    assert_eq!(pair.found("")?, holds("a", b"old"));
    Ok(())
}

/// Stop at each step of an update to a new ID, restart, and finish it. A later version can appear
/// in the meantime.
#[test]
fn a_crash_at_any_step_of_an_update_to_a_new_id_is_repaired() -> io::Result<()> {
    let newest = (4, "a", &b"newest"[..]);
    for listed in [NEW, newest] {
        let mut step = 0;
        loop {
            let mut pair = synced()?;
            pair.catalog = listing(&[NEW])?;
            let mut left = step;
            let mut at = None;
            let mut stop = |boundary| {
                if left == 0 {
                    at = Some(boundary);
                    return Err(io::Error::other("crash"));
                }
                left -= 1;
                Ok(())
            };
            let source = pair.source()?;
            let read = || Ok(source.clone());
            let write = |_: &Operation, _: u64, stage: &mut Stage<'_>| stage.write_all(b"new");
            let rescan = super::super::Rescan {
                account: 7,
                revision: pair.profile.current()?.0,
                pair: "films",
                now: SystemTime::now(),
            };
            let result = pair.profile.rescan_with(rescan, read, write, &mut stop);
            let Some(at) = at else {
                result?;
                assert!(step > 12, "{step}");
                break;
            };
            assert!(result.is_err(), "{at:?}");
            let mut pair = pair.reopen()?;
            let found = pair.found("")?;
            let whole =
                found.is_empty() || found == holds("a", b"old") || found == holds("a", b"new");
            assert!(whole, "{at:?} {found:?}");
            pair.catalog = listing(&[listed])?;
            pair.catch_up(&[NEW, newest])?;
            assert_eq!(pair.found("")?, holds("a", listed.2), "{at:?}");
            let mut pair = pair.reopen()?;
            assert_eq!(pair.survey()?, [], "{at:?}");
            assert_eq!(pair.plan()?, [], "{at:?}");
            step += 1;
        }
    }
    Ok(())
}
