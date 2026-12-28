//! A file that is at the place that put.io lists, although Sync recorded another one.

use super::renewed::{complete, entry};
use super::*;
use crate::folders::{BORN, Reason};
use crate::planner::{Action, Side};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

pub(super) const OLD: u64 = 90;
pub(super) const NEW: u64 = 91;
/// The ID, the folder, the name and the bytes.
pub(super) type Listed<'a> = (u64, u64, &'a str, &'a [u8]);
pub(super) const A: Listed<'static> = (2, OLD, "a", b"one");
pub(super) const B: Listed<'static> = (3, OLD, "b", b"other");

pub(super) fn library(files: &[Listed]) -> io::Result<Catalog> {
    let folders = [entry(OLD, 0, "Old", None), entry(NEW, 0, "New", None)];
    let files = files
        .iter()
        .map(|&(id, parent, name, bytes)| entry(id, parent, name, Some(bytes)));
    complete(folders.into_iter().chain(files))
}

impl Pair {
    pub(super) fn check_moves(&self) -> io::Result<()> {
        let scan = self
            .profile
            .poll_file(&self.catalog, "films", None, (false, true))?;
        let key = super::super::scope(&scan.baseline.directory, &scan.identity)?;
        self.profile
            .survey_reads(&self.catalog, "films", &key, scan)?;
        self.profile.reads.wait_idle();
        Ok(())
    }

    pub(super) fn with(files: &[Listed]) -> io::Result<Self> {
        let mut pair = Pair::new(&[])?;
        fs::create_dir(pair.local.join("New"))?;
        let ids: Vec<_> = files.iter().map(|file| file.0).collect();
        assert_eq!(pair.lists(files)?, ids);
        Ok(pair)
    }

    /// Act like the daemon until nothing is left to do. Return the files that it downloaded.
    pub(super) fn lists(&mut self, files: &[Listed]) -> io::Result<Vec<u64>> {
        self.catalog = library(files)?;
        self.follow_all(|id| files.iter().find(|file| file.0 == id).expect("a file").3)
    }

    pub(super) fn follow_all<'b>(
        &mut self,
        bytes: impl Fn(u64) -> &'b [u8],
    ) -> io::Result<Vec<u64>> {
        let mut done = Vec::new();
        for _ in 0..4 {
            let before = crate::folders::READS.get();
            let next = self.survey()?;
            assert_eq!(crate::folders::READS.get(), before, "only the worker reads");
            for next in next {
                let request = match next {
                    Next::Resume(request) => request,
                    Next::Download(id) => {
                        let source = self.source()?;
                        let profile = &mut self.profile;
                        match profile.request_download(&source, "films", id, |_| Ok(()))? {
                            Some(request) => request,
                            None => continue,
                        }
                    }
                };
                let id = self.profile.operation(7, &request)?.mapping.id;
                self.complete(&request, bytes(id))?;
                done.push(id);
            }
            self.profile.reads.wait_idle();
        }
        done.sort_unstable();
        Ok(done)
    }

    pub(super) fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        fs::rename(self.local.join(from), self.local.join(to))
    }

    /// Every file, by its path.
    pub(super) fn tree(&self) -> io::Result<Vec<(String, String)>> {
        let mut found = Vec::new();
        for folder in ["", "New", "Old"] {
            for item in fs::read_dir(self.local.join(folder))? {
                let item = item?;
                let name = item.file_name().into_string().expect("a name");
                if item.file_type()?.is_file() && !name.starts_with(".putio") {
                    let path = PathBuf::from(folder).join(name);
                    let bytes = String::from_utf8(fs::read(item.path())?).expect("text");
                    found.push((path.to_str().expect("a path").to_owned(), bytes));
                }
            }
        }
        found.sort();
        Ok(found)
    }

    pub(super) fn place(&self, id: u64) -> io::Result<PathBuf> {
        let key = self.key()?;
        let op = self.profile.journal.last_download(&key, id);
        Ok(op.expect("a record").local_path())
    }

    pub(super) fn key(&self) -> io::Result<Vec<u8>> {
        self.profile.latest(7)?.expect("an operation").pair_key()
    }

    pub(super) fn actions(&self) -> io::Result<Vec<(String, Action)>> {
        let items = self.profile.plan(&self.catalog, "films")?.into_iter();
        let text = |path: PathBuf| path.to_str().expect("a path").to_owned();
        Ok(items.map(|item| (text(item.path), item.action)).collect())
    }
}

pub(super) fn tree(files: &[(&str, &str)]) -> Vec<(String, String)> {
    let files = files.iter();
    files.map(|&(a, b)| (a.to_owned(), b.to_owned())).collect()
}

#[test]
fn a_file_moved_on_both_sides_gets_new_versions() -> io::Result<()> {
    for (folder, name, to) in [(OLD, "z", "Old/z"), (NEW, "a", "New/a"), (0, "z", "z")] {
        for at_once in [false, true] {
            let mut pair = Pair::with(&[A, B])?;
            pair.rename("Old/a", to)?;
            if !at_once {
                assert_eq!(pair.lists(&[(2, folder, name, b"one"), B])?, [0; 0]);
                assert_eq!(pair.place(2)?, PathBuf::from(to));
                assert_eq!(pair.actions()?, []);
                pair = pair.reopen()?;
            }
            let next = (2, folder, name, &b"second"[..]);
            assert_eq!(pair.lists(&[next, B])?, [2], "{to} {at_once}");
            pair = pair.reopen()?;
            assert_eq!(pair.lists(&[next, B])?, [0; 0]);
            let mut files = tree(&[("Old/b", "other"), (to, "second")]);
            files.sort();
            assert_eq!(pair.tree()?, files);
        }
    }
    Ok(())
}

#[test]
fn a_name_that_changes_only_its_form_keeps_getting_new_versions() -> io::Result<()> {
    for (old, new, local) in [
        ("film", "FILM", "film"),
        ("\u{e9}", "e\u{301}", "\u{e9}"),
        ("a:b", "a_b", "a_b"),
    ] {
        let mut pair = Pair::with(&[(2, OLD, old, b"one")])?;
        assert_eq!(pair.lists(&[(2, OLD, new, b"one")])?, [0; 0]);
        assert_eq!(pair.lists(&[(2, OLD, new, b"second")])?, [2], "{new}");
        assert_eq!(pair.lists(&[(2, OLD, old, b"third")])?, [2], "{old}");
        let path = pair.local.join("Old").join(local);
        assert_eq!(fs::read(path)?, b"third");
        assert_eq!(fs::read_dir(pair.local.join("Old"))?.count(), 1);
    }
    Ok(())
}

#[test]
fn files_that_traded_or_shifted_their_names_are_recorded() -> io::Result<()> {
    let c = (4, OLD, "c", &b"third"[..]);
    let mut pair = Pair::with(&[A, B, c])?;
    pair.rename("Old/a", "spare")?;
    pair.rename("Old/b", "Old/a")?;
    pair.rename("spare", "Old/b")?;
    pair.rename("Old/c", "New/a")?;
    let listed = [
        (2, OLD, "b", &b"one"[..]),
        (3, OLD, "a", b"other"),
        (4, NEW, "a", b"third"),
    ];
    pair.catalog = library(&listed)?;
    let source = pair.source()?;
    let read = || Ok(source.clone());
    let survey = pair.profile.survey(7, "films", &source, read, |_| Ok(()))?;
    assert!(survey.checking, "the next survey comes after the reads");
    assert_eq!(pair.lists(&listed)?, [0; 0]);
    let places = ["Old/b", "Old/a", "New/a"].map(PathBuf::from);
    for (id, place) in (2..).zip(places) {
        assert_eq!(pair.place(id)?, place);
    }
    pair = pair.reopen()?;
    for (from, to) in [("Old/b", "spare"), ("New/a", "New/b"), ("spare", "New/a")] {
        pair.rename(from, to)?;
    }
    let listed = [
        (2, NEW, "a", &b"new one"[..]),
        (3, OLD, "a", b"new other"),
        (4, NEW, "b", b"new third"),
    ];
    assert_eq!(pair.lists(&listed)?, [2, 3, 4]);
    pair.reopen()?;
    Ok(())
}

#[test]
fn only_the_saved_bytes_at_the_listed_place_move_a_record() -> io::Result<()> {
    let listed = (2, NEW, "z", &b"one"[..]);
    let mut pair = Pair::with(&[A, B])?;
    pair.rename("Old/a", "New/z")?;
    fs::write(pair.local.join("New/z"), b"two")?;
    assert_eq!(pair.lists(&[listed, B])?, [0; 0]);
    assert_eq!(pair.place(2)?, PathBuf::from("Old/a"));
    assert_eq!(pair.actions()?, [("New/z".into(), Action::Conflict)]);

    let mut pair = Pair::with(&[A, B])?;
    pair.rename("Old/a", "New/y")?;
    pair.lists(&[listed, B])?;
    assert_eq!(pair.place(2)?, PathBuf::from("Old/a"));
    assert_eq!(pair.tree()?, tree(&[("New/y", "one"), ("Old/b", "other")]));

    for bytes in [&b"my own"[..], b"two", b"one"] {
        let mut pair = Pair::with(&[A, B])?;
        fs::remove_file(pair.local.join("Old/a"))?;
        fs::write(pair.local.join("New/z"), bytes)?;
        let inode = pair.inode("New/z")?;
        pair = pair.reuse(2, inode)?;
        assert_eq!(
            pair.lists(&[(2, NEW, "z", b"newer"), B])?,
            match bytes {
                b"one" => vec![2],
                _ => vec![],
            }
        );
        if bytes != b"one" {
            assert_eq!(fs::read(pair.local.join("New/z"))?, bytes);
        }
    }
    Ok(())
}

#[test]
fn a_file_at_its_own_place_keeps_its_inode() -> io::Result<()> {
    let twin = (3, NEW, "z", &b"one"[..]);
    let mut pair = Pair::with(&[A, twin])?;
    fs::remove_file(pair.local.join("Old/a"))?;
    let inode = pair.inode("New/z")?;
    pair = pair.reuse(2, inode)?;
    let listed = [(2, NEW, "z", &b"one"[..]), (3, OLD, "a", b"one")];
    pair.lists(&listed)?;
    assert_eq!(pair.place(3)?, PathBuf::from("Old/a"));
    assert_eq!(pair.inode("Old/a")?, inode);
    assert_ne!(pair.place(2)?, PathBuf::from("New/z"));
    Ok(())
}

#[test]
fn the_name_of_a_file_that_is_gone_becomes_free() -> io::Result<()> {
    for elsewhere in [false, true] {
        let mut pair = Pair::with(&[A, B])?;
        match elsewhere {
            false => fs::remove_file(pair.local.join("Old/a"))?,
            true => pair.rename("Old/a", "kept")?,
        }
        pair.rename("Old/b", "Old/a")?;
        assert_eq!(pair.lists(&[(3, OLD, "a", b"other")])?, [0; 0]);
        assert_eq!(pair.place(3)?, PathBuf::from("Old/a"));
        pair = pair.reopen()?;
        assert_eq!(pair.lists(&[(3, OLD, "a", b"better")])?, [3]);
        let back = [(2, NEW, "a", &b"one"[..]), (3, OLD, "a", b"better")];
        assert_eq!(pair.lists(&back)?, [0; 0], "the removal is remembered");
        assert_eq!(fs::read(pair.local.join("Old/a"))?, b"better");
    }
    let mut pair = Pair::with(&[A, B])?;
    pair.rename("Old/a", "kept")?;
    pair.rename("Old/b", "Old/a")?;
    let listed = [(2, NEW, "a", &b"one"[..]), (3, OLD, "a", b"other")];
    pair.lists(&listed)?;
    assert_eq!(pair.place(2)?, PathBuf::from("Old/a"), "not deleted");
    assert_eq!(pair.place(3)?, PathBuf::from("Old/b"));
    Ok(())
}

#[test]
fn a_moved_file_with_a_new_id_stays_and_is_never_replaced() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    pair.rename("Old/a", "New/a")?;
    assert_eq!(pair.lists(&[(12, NEW, "a", b"second"), B])?, [0; 0]);
    assert_eq!(pair.actions()?, [("New/a".into(), Action::Conflict)]);
    assert_eq!(fs::read(pair.local.join("New/a"))?, b"one");

    let mut pair = Pair::with(&[A, B])?;
    pair.rename("Old/a", "New/a")?;
    pair.lists(&[(2, NEW, "a", b"one"), B])?;
    assert_eq!(pair.lists(&[(12, NEW, "a", b"second"), B])?, [12]);
    assert_eq!(fs::read(pair.local.join("New/a"))?, b"second");
    pair.reopen()?;
    Ok(())
}

#[test]
fn a_file_deleted_after_its_move_stays_deleted_until_it_is_wanted() -> io::Result<()> {
    let listed = [(2, NEW, "a", &b"one"[..]), B];
    let mut pair = Pair::with(&[A, B])?;
    pair.rename("Old/a", "New/a")?;
    pair.lists(&listed)?;
    fs::remove_file(pair.local.join("New/a"))?;
    assert_eq!(pair.lists(&listed)?, [0; 0]);
    pair = pair.reopen()?;
    let items = pair.profile.plan_pages(&pair.catalog, "films".into())?;
    let last = items.items.last().expect("a deleted file");
    assert_eq!(
        (last.remote, last.action),
        (Some(2), Action::ReviewMissing(Side::Local))
    );
    pair.restore(2)?;
    assert_eq!(pair.lists(&listed)?, [2]);
    assert_eq!(fs::read(pair.local.join("New/a"))?, b"one");
    Ok(())
}

#[test]
fn new_places_are_recorded_in_steps_and_never_in_part() -> io::Result<()> {
    const RECORDS: usize = super::super::RECORDS;
    let names: Vec<_> = (0..RECORDS + 8).map(|at| format!("{at:02}")).collect();
    let list = |folder, shift: usize| -> Vec<(u64, u64, &str, &[u8])> {
        let ids = (0..names.len()).map(|at| (at + names.len() - shift) % names.len());
        let ids = ids.map(|at| 100 + at as u64);
        let files = ids.zip(&names);
        files
            .map(|(id, name)| (id, folder, name.as_str(), &b"same"[..]))
            .collect()
    };
    let mut pair = Pair::with(&[])?;
    let listed = list(OLD, 0);
    assert_eq!(pair.lists(&listed)?.len(), names.len());
    fs::remove_file(pair.local.join("Old/71"))?;
    for (at, name) in names.iter().enumerate().skip(1).rev() {
        pair.rename(&format!("Old/{}", names[at - 1]), &format!("Old/{name}"))?;
    }
    pair.catalog = library(&list(OLD, 1)[1..])?;
    pair.survey()?;
    pair.profile.reads.wait_idle();
    let before = pair.profile.journal.runtime()?;
    let source = pair.source()?;
    let read = || Ok(source.clone());
    let crash = |at| match at {
        Boundary::Recording => Err(io::Error::other("crash")),
        _ => Ok(()),
    };
    let failed = pair.profile.survey(7, "films", &source, read, crash);
    assert!(failed.is_err());
    pair = pair.reopen()?;
    assert_eq!(pair.profile.journal.runtime()?, before);
    let mut found = Vec::new();
    for _ in 0..3 {
        let before = pair.profile.journal.runtime()?.0;
        let survey = pair.profile.survey(7, "films", &source, read, |_| Ok(()))?;
        assert_eq!(survey.next.len(), 0);
        found.push((pair.profile.journal.runtime()?.0 - before, survey.again));
        pair = pair.reopen()?;
    }
    assert_eq!(found, [(RECORDS as u64 + 1, true), (7, true), (0, false)]);
    assert_eq!(pair.actions()?, []);

    pair.rename("Old/01", "spare")?;
    for at in 2..names.len() {
        pair.rename(&format!("Old/{at:02}"), &format!("Old/{:02}", at - 1))?;
    }
    pair.rename("spare", &format!("Old/{}", names[names.len() - 1]))?;
    let mut ring = list(OLD, 0);
    ring.pop();
    ring.rotate_left(1);
    for (file, name) in ring.iter_mut().zip(&names[1..]) {
        file.2 = name;
    }
    pair.catalog = library(&ring)?;
    pair.survey()?;
    pair.profile.reads.wait_idle();
    let before = pair.profile.journal.runtime()?.0;
    pair.survey()?;
    let recorded = pair.profile.journal.runtime()?.0 - before;
    assert_eq!(recorded, RECORDS as u64 + 7, "a ring is never split");
    assert_eq!(pair.reopen()?.actions()?, []);
    Ok(())
}

/// The files that stay after the reader finishes. What only blocks a download is left out.
pub(super) fn kept(pair: &mut Pair) -> io::Result<Vec<(String, Reason)>> {
    let mut survey = pair.survey_once()?;
    if survey.checking {
        pair.profile.reads.wait_idle();
        survey = pair.survey_once()?;
    }
    let text = |path: PathBuf| path.to_str().expect("a path").to_owned();
    let blocks = |reason: &Reason| matches!(reason, Reason::Conflict | Reason::FolderName(_));
    let kept = survey.kept.into_iter().filter(|kept| !blocks(&kept.reason));
    Ok(kept.map(|kept| (text(kept.path), kept.reason)).collect())
}

#[test]
fn a_file_follows_its_place_on_putio() -> io::Result<()> {
    for (folder, name, to) in [
        (OLD, "z", "Old/z"),
        (NEW, "a", "New/a"),
        (NEW, "z", "New/z"),
        (0, "a:b", "a_b"),
    ] {
        for restart in [false, true] {
            let mut pair = Pair::with(&[A, B])?;
            let inode = pair.inode("Old/a")?;
            if restart {
                pair = pair.reopen()?;
            }
            let listed = (2, folder, name, &b"one"[..]);
            assert_eq!(pair.lists(&[listed, B])?, [0; 0], "{to}");
            assert_eq!(pair.inode(to)?, inode);
            assert_eq!(pair.place(2)?, PathBuf::from(to));
            assert_eq!(kept(&mut pair)?, []);
            assert_eq!(pair.actions()?, []);
            let mut files = tree(&[("Old/b", "other"), (to, "one")]);
            files.sort();
            assert_eq!(pair.tree()?, files);
            pair = pair.reopen()?;
            assert_eq!(pair.lists(&[(2, folder, name, b"second"), B])?, [2]);
            assert_eq!(fs::read(pair.local.join(to))?, b"second");
        }
    }
    Ok(())
}

#[test]
fn a_removed_folder_and_the_names_behind_it_need_fresh_checks() -> io::Result<()> {
    fresh_checks(false)
}

#[test]
fn confirming_a_deletion_does_not_cancel_a_move_check() -> io::Result<()> {
    fresh_checks(true)
}

fn fresh_checks(returned: bool) -> io::Result<()> {
    let c = (4, OLD, "c", &b"one"[..]);
    let saved = (5, NEW, "saved", &b"saved"[..]);
    let mut pair = Pair::with(&[A, B, c, saved])?;
    let new = pair.local.join("New");
    let away = pair._temp.path().join("away");
    if returned {
        fs::remove_file(new.join("saved"))?;
        fs::rename(&new, &away)?;
    } else {
        fs::remove_dir_all(&new)?;
    }
    pair.catalog = library(&[
        (2, NEW, "a", b"one"),
        (3, NEW, "b", b"other"),
        (4, OLD, "a", b"one"),
        saved,
    ])?;
    pair.check_moves()?;
    let blocked = pair.survey_once()?;
    for (id, reason) in [
        (2, Reason::FolderRemoved),
        (3, Reason::FolderRemoved),
        (4, Reason::NameTaken),
    ] {
        assert!(
            blocked
                .kept
                .iter()
                .any(|item| item.remote == Some(id) && item.reason == reason),
            "{blocked:?}"
        );
    }
    for (name, old, edit) in [
        ("a", &b"one"[..], &b"two"[..]),
        ("b", b"other", b"third"),
        ("c", b"one", b"own"),
    ] {
        let file = pair.local.join("Old").join(name);
        fs::write(&file, edit)?;
        let stat = rustix::fs::stat(&file)?;
        let stamp = crate::folders::Stamp::of(&stat).expect("a file");
        pair.profile.reads.hide_stamp_change(
            stat.st_ino,
            stamp,
            crate::planner::Verified::of(old),
        )?;
    }
    let attempts = pair.profile.reads.attempts();
    let first = if returned {
        fs::rename(&away, &new)?;
        confirm_during_read(&mut pair)?
    } else {
        fs::create_dir(&new)?;
        pair.survey_once()?
    };
    pair.profile.reads.wait_idle();
    let last = pair.survey_once()?;
    let reads = pair.profile.reads.attempts() - attempts;
    assert_eq!(
        pair.tree()?,
        tree(&[("Old/a", "two"), ("Old/b", "third"), ("Old/c", "own")]),
        "{reads} reads"
    );
    assert_eq!(reads, 3);
    assert!(first.checking && !last.checking && !last.again);
    assert_eq!(
        last.kept
            .iter()
            .filter(|item| item.reason == Reason::Edited)
            .count(),
        3,
        "{last:?}"
    );
    Ok(())
}

fn confirm_during_read(pair: &mut Pair) -> io::Result<Survey> {
    let (started, wait) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let timeout = Duration::from_secs(10);
    let inode = pair.inode("Old/c")?;
    pair.profile.reads.before_read(inode, move || {
        started.send(()).unwrap();
        resume.recv_timeout(timeout).unwrap();
    });
    let source = pair.source()?;
    let read = || Source::new(pair.catalog.clone(), Default::default());
    let first = pair.profile.survey(7, "films", &source, read, |at| {
        if at == Boundary::ConfirmingRemoval {
            wait.recv_timeout(timeout).unwrap();
        }
        Ok(())
    })?;
    release.send(()).unwrap();
    assert!(first.removed.is_some());
    Ok(first)
}

#[test]
fn failed_moves_wait_while_the_other_batches_finish() -> io::Result<()> {
    const FAILED: usize = 15;
    const TOTAL: usize = FAILED + 100;
    let names: Vec<_> = (0..TOTAL).map(|at| format!("f{at}")).collect();
    let targets: Vec<_> = (0..TOTAL).map(|at| format!("t{at}")).collect();
    let old: Vec<_> = (100..)
        .zip(&names)
        .map(|(id, name)| (id, OLD, name.as_str(), &b"one"[..]))
        .collect();
    let mut pair = Pair::with(&old)?;
    let new = pair.local.join("New");
    let permissions = new.metadata()?.permissions();
    fs::set_permissions(&new, PermissionsExt::from_mode(0o555))?;
    if fs::File::create(new.join("probe")).is_ok() {
        return Ok(());
    }
    let mut listed: Vec<_> = (100..)
        .zip(&targets)
        .enumerate()
        .map(|(at, (id, name))| {
            (
                id,
                if at < FAILED { NEW } else { OLD },
                name.as_str(),
                &b"one"[..],
            )
        })
        .collect();
    listed.push((9, OLD, "f0", b"another"));
    pair.catalog = library(&listed)?;
    let attempts = pair.profile.reads.attempts();
    let mut batches = 0;
    for _ in 0..=TOTAL * 2 {
        let survey = pair.survey_once()?;
        pair.profile.plan(&pair.catalog, "films")?;
        pair.profile.reads.wait_idle();
        assert!(survey.next.is_empty(), "{survey:?}");
        if survey.checking {
            continue;
        }
        assert_eq!(
            survey
                .kept
                .iter()
                .filter(|item| matches!(item.reason, Reason::Failed(_)))
                .count(),
            FAILED
        );
        if !survey.again {
            break;
        }
        batches += 1;
    }
    let reads = pair.profile.reads.attempts() - attempts;
    assert_eq!(reads, TOTAL, "{batches} batches");
    assert_eq!(batches, 8);
    for name in &targets[FAILED..] {
        assert_eq!(fs::read(pair.local.join("Old").join(name))?, b"one");
    }
    fs::set_permissions(&new, permissions)?;
    assert!(pair.survey_once()?.checking);
    pair.profile.reads.wait_idle();
    assert_eq!(pair.profile.reads.attempts() - attempts, TOTAL + FAILED);
    assert!(pair.survey_once()?.again);
    assert_eq!(fs::read_dir(&new)?.count(), FAILED);
    assert_eq!(pair.survey()?, [Next::Download(9)]);
    Ok(())
}

#[test]
fn a_later_batch_waits_for_the_name_of_a_failed_move() -> io::Result<()> {
    let names: Vec<_> = (0..15).map(|at| format!("f{at}")).collect();
    let mut old = vec![A];
    let mut listed = vec![
        (2, NEW, "a", &b"one"[..]),
        (100, OLD, "a", b"last"),
        (101, OLD, "last", b"new"),
    ];
    for (id, name) in (10..).zip(&names) {
        old.push((id, OLD, name, b"one"));
        listed.push((id, 0, name, b"one"));
    }
    old.push((100, OLD, "last", b"last"));
    let mut pair = Pair::with(&old)?;
    pair.catalog = library(&listed)?;
    let new = pair.local.join("New");
    let permissions = new.metadata()?.permissions();
    fs::set_permissions(&new, PermissionsExt::from_mode(0o555))?;
    if fs::File::create(new.join("probe")).is_ok() {
        return Ok(());
    }
    pair.check_moves()?;
    let first = pair.survey_once()?;
    assert!(first.again && first.next.is_empty());
    let last = pair.survey_once()?;
    assert!(
        !last.again && !last.checking && last.next.is_empty(),
        "{last:?}"
    );
    fs::set_permissions(&new, permissions)?;
    pair.profile.retry_downloads(7, "films")?;
    let attempts = pair.profile.reads.attempts();
    assert!(pair.survey_once()?.checking);
    pair.profile.reads.wait_idle();
    assert_eq!(pair.profile.reads.attempts() - attempts, 2);
    assert!(pair.survey_once()?.again);
    assert_eq!(pair.survey()?, [Next::Download(101)]);
    Ok(())
}

#[test]
fn a_blocked_survey_cannot_confirm_a_later_move() -> io::Result<()> {
    const HAND: &str = "0123456789abcdef0123456789abcdef";
    let mut pair = Pair::with(&[A])?;
    pair.catalog = library(&[A, B])?;
    let source = pair.source()?;
    let revision = pair.profile.current()?.0;
    pair.profile
        .prepare_local(&source, revision, "films", 3, HAND, |_| Ok(()))?;
    pair.catalog = library(&[(2, NEW, "a", b"one"), B])?;
    let before = pair.profile.reads.attempts();
    for _ in 0..2 {
        assert!(pair.survey_once()?.next.is_empty());
        pair.profile.reads.wait_idle();
    }
    assert_eq!(pair.profile.reads.attempts(), before);
    hide_edit(&pair)?;
    let source = pair.source()?;
    pair.profile.cancel(7, HAND, || Ok(source), |_| Ok(()))?;
    check_edit(&mut pair)
}

#[test]
fn manual_work_ends_a_sweep_before_the_next_survey() -> io::Result<()> {
    const HAND: &str = "0123456789abcdef0123456789abcdef";
    let mut pair = Pair::with(&[A])?;
    pair.catalog = library(&[(2, NEW, "a", b"one"), B])?;
    assert!(pair.survey_once()?.checking);
    pair.profile.reads.wait_idle();
    let source = pair.source()?;
    let revision = pair.profile.current()?.0;
    pair.profile
        .prepare_local(&source, revision, "films", 3, HAND, |_| Ok(()))?;
    hide_edit(&pair)?;
    pair.profile.cancel(7, HAND, || Ok(source), |_| Ok(()))?;
    check_edit(&mut pair)
}

#[test]
fn a_plan_cannot_confirm_a_later_move() -> io::Result<()> {
    let mut pair = Pair::with(&[A])?;
    pair.catalog = library(&[(2, NEW, "a", b"one")])?;
    let before = pair.profile.reads.attempts();
    pair.profile.plan(&pair.catalog, "films")?;
    pair.profile.reads.wait_idle();
    assert_eq!(pair.profile.reads.attempts(), before);
    hide_edit(&pair)?;
    check_edit(&mut pair)
}

#[test]
fn a_listing_failure_discards_a_confirmed_move() -> io::Result<()> {
    let mut pair = Pair::with(&[A])?;
    pair.catalog = library(&[(2, NEW, "a", b"one")])?;
    assert!(pair.survey_once()?.checking);
    pair.profile.reads.wait_idle();
    pair.profile.end_move_sweep(7, "films");
    hide_edit(&pair)?;
    check_edit(&mut pair)
}

#[test]
fn retry_discards_a_confirmed_move() -> io::Result<()> {
    let mut pair = Pair::with(&[A])?;
    pair.catalog = library(&[(2, NEW, "a", b"one")])?;
    assert!(pair.survey_once()?.checking);
    pair.profile.reads.wait_idle();
    hide_edit(&pair)?;
    pair.profile.retry_downloads(7, "films")?;
    check_edit(&mut pair)
}

fn hide_edit(pair: &Pair) -> io::Result<()> {
    let file = pair.local.join("Old/a");
    fs::write(&file, b"two")?;
    let stat = rustix::fs::stat(&file)?;
    let stamp = crate::folders::Stamp::of(&stat).expect("a file");
    pair.profile
        .reads
        .hide_stamp_change(stat.st_ino, stamp, crate::planner::Verified::of(b"one"))
}

fn check_edit(pair: &mut Pair) -> io::Result<()> {
    let attempts = pair.profile.reads.attempts();
    let first = pair.survey_once()?;
    pair.profile.reads.wait_idle();
    let last = pair.survey_once()?;
    assert_eq!(pair.tree()?, tree(&[("Old/a", "two")]));
    assert!(first.checking && !last.checking && !last.again);
    assert_eq!(pair.profile.reads.attempts(), attempts + 1);
    assert_eq!(last.kept[0].reason, Reason::Edited);
    Ok(())
}

#[test]
fn a_failed_move_checks_the_file_again_before_retrying() -> io::Result<()> {
    let mut pair = Pair::with(&[A])?;
    pair.catalog = library(&[(2, NEW, "a", b"one")])?;
    let destination = pair.local.join("New");
    let permissions = destination.metadata()?.permissions();
    fs::set_permissions(&destination, PermissionsExt::from_mode(0o555))?;
    if fs::File::create(destination.join("probe")).is_ok() {
        return Ok(());
    }
    pair.check_moves()?;
    let failed = pair.survey_once()?;
    assert!(!failed.checking && !failed.again && failed.next.is_empty());
    assert!(matches!(failed.kept[0].reason, Reason::Failed(_)));
    hide_edit(&pair)?;
    fs::set_permissions(&destination, permissions)?;
    let attempts = pair.profile.reads.attempts();
    let retry = pair.survey_once()?;
    pair.profile.reads.wait_idle();
    let settled = pair.survey_once()?;
    assert_eq!(pair.tree()?, tree(&[("Old/a", "two")]));
    assert!(retry.checking && !retry.again);
    assert_eq!(pair.profile.reads.attempts(), attempts + 1);
    assert!(!settled.checking && !settled.again && settled.next.is_empty());
    assert_eq!(settled.kept[0].reason, Reason::Edited);
    Ok(())
}

#[test]
fn a_download_cannot_create_a_folder_at_a_move_destination() -> io::Result<()> {
    let mut pair = Pair::new(&[(2, "old", b"one")])?;
    let request = pair.request(2)?;
    pair.complete(&request, b"one")?;
    pair.catalog = complete([
        entry(2, 0, "Show", Some(b"one")),
        entry(3, 0, "Show", None),
        entry(4, 3, "inside", None),
        entry(5, 4, "movie", Some(b"two")),
        entry(6, 0, "Other", None),
        entry(7, 6, "Show", Some(b"three")),
    ])?;
    pair.touch("old")?;
    // First the ordinary read, then the check immediately before moving.
    for _ in 0..2 {
        let waiting = pair.survey_once()?;
        assert!(waiting.checking, "{waiting:?}");
        assert_eq!(waiting.next, [Next::Download(7)]);
        pair.profile.reads.wait_idle();
    }
    let moved = pair.survey_once()?;
    assert!(moved.again);
    assert_eq!(moved.next, [Next::Download(7)]);
    assert_eq!(fs::read(pair.local.join("Show"))?, b"one");
    Ok(())
}

#[test]
fn a_pending_move_reserves_every_name_in_its_chain() -> io::Result<()> {
    check_chain(false)
}

#[test]
fn an_ordinary_read_reserves_every_name_in_its_chain() -> io::Result<()> {
    check_chain(true)
}

fn check_chain(touch: bool) -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    let first = (2, OLD, "b", &b"one"[..]);
    pair.catalog = library(&[first, (3, OLD, "c", b"other")])?;
    pair.check_moves()?;
    if touch {
        pair.touch("Old/b")?;
    }
    let attempts = pair.profile.reads.attempts();
    let listed = [first, (3, OLD, "d", b"other"), (4, OLD, "a", b"new")];
    pair.catalog = library(&listed)?;
    let passes = if touch { 2 } else { 1 };
    for _ in 0..passes {
        let waiting = pair.survey_once()?;
        assert!(waiting.next.is_empty(), "{waiting:?}");
        assert!(waiting.kept.is_empty(), "{waiting:?}");
        assert!(waiting.checking, "{waiting:?}");
        assert_eq!(pair.tree()?, tree(&[("Old/a", "one"), ("Old/b", "other")]));
        pair.profile.reads.wait_idle();
    }
    let moved = pair.survey_once()?;
    assert!(moved.again && moved.next.is_empty(), "{moved:?}");
    assert_eq!(pair.tree()?, tree(&[("Old/b", "one"), ("Old/d", "other")]));
    assert_eq!(pair.survey()?, [Next::Download(4)]);
    let reads = pair.profile.reads.attempts() - attempts;
    assert!(if touch { reads <= 3 } else { reads == 1 }, "{reads} reads");
    assert_eq!(pair.lists(&listed)?, [4]);
    assert_eq!(
        pair.tree()?,
        tree(&[("Old/a", "new"), ("Old/b", "one"), ("Old/d", "other")])
    );
    Ok(())
}

#[test]
fn a_move_check_only_confirms_the_same_move_until_stop_or_restart() -> io::Result<()> {
    let mut pair = Pair::with(&[A])?;
    for (name, stop) in [("first", false), ("second", true), ("second", false)] {
        pair.catalog = library(&[(2, NEW, name, b"one")])?;
        let attempts = pair.profile.reads.attempts();
        assert!(pair.survey_once()?.checking);
        pair.profile.reads.wait_idle();
        assert_eq!(pair.profile.reads.attempts(), attempts + 1);
        assert_eq!(pair.tree()?, tree(&[("Old/a", "one")]));
        if stop {
            pair.profile.stop(true)?;
            pair.profile.stop(false)?;
        }
    }
    pair = pair.reopen()?;
    assert!(pair.survey_once()?.checking);
    pair.profile.reads.wait_idle();
    assert!(pair.survey_once()?.again);
    assert_eq!(pair.tree()?, tree(&[("New/second", "one")]));
    Ok(())
}

#[test]
fn a_moved_file_is_not_read_again_after_a_restart() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    pair.catalog = library(&[(2, NEW, "a", b"one"), B])?;
    let source = pair.source()?;
    let read = || Ok(source.clone());
    assert!(pair.survey_once()?.checking);
    pair.profile.reads.wait_idle();
    pair.profile.survey(7, "films", &source, read, |_| Ok(()))?;
    assert!(pair.local.join("New/a").exists());
    let mut pair = pair.reopen()?;
    let survey = pair.profile.survey(7, "films", &source, read, |_| Ok(()))?;
    assert!(!survey.checking);
    Ok(())
}

#[test]
fn a_missing_folder_is_created_for_a_moved_file() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    fs::remove_dir(pair.local.join("New"))?;
    let listed = (2, NEW, "a", &b"one"[..]);
    pair.lists(&[listed, B])?;
    assert_eq!(pair.tree()?, tree(&[("New/a", "one"), ("Old/b", "other")]));

    let mut pair = Pair::with(&[A, (3, NEW, "b", b"other")])?;
    fs::remove_dir_all(pair.local.join("New"))?;
    let listed = [listed, (3, NEW, "b", b"other")];
    assert_eq!(pair.lists(&listed)?, [0; 0]);
    assert!(!pair.local.join("New").exists());
    let stays = [("Old/a".into(), Reason::FolderRemoved)];
    assert_eq!(kept(&mut pair)?, stays);
    Ok(())
}

#[test]
fn a_chain_of_new_names_finishes_and_a_trade_stays() -> io::Result<()> {
    let c = (4, OLD, "c", &b"third"[..]);
    let mut pair = Pair::with(&[A, B, c])?;
    let listed = [
        (2, OLD, "b", &b"one"[..]),
        (3, OLD, "c", b"other"),
        (4, NEW, "a", b"third"),
        (5, OLD, "a", b"new file"),
    ];
    assert_eq!(pair.lists(&listed)?, [5], "the new file waits for its name");
    let files = [
        ("New/a", "third"),
        ("Old/a", "new file"),
        ("Old/b", "one"),
        ("Old/c", "other"),
    ];
    assert_eq!(pair.tree()?, tree(&files));
    pair = pair.reopen()?;

    let trade = [
        (2, OLD, "c", &b"one"[..]),
        (3, OLD, "b", b"other"),
        (4, NEW, "a", b"third"),
        (5, OLD, "a", b"new file"),
    ];
    assert_eq!(pair.lists(&trade)?, [0; 0]);
    assert_eq!(pair.tree()?, tree(&files));
    let stay = ["Old/b", "Old/c"].map(|path| (path.to_owned(), Reason::NameTaken));
    assert_eq!(kept(&mut pair)?, stay);
    Ok(())
}

#[test]
fn an_edited_file_and_a_taken_name_stay() -> io::Result<()> {
    let listed = [(2, NEW, "a", &b"one"[..]), B];
    for replaced in [false, true] {
        let mut pair = Pair::with(&[A, B])?;
        if replaced {
            fs::write(pair.local.join("mine"), b"my own")?;
            pair.rename("mine", "Old/a")?;
        } else {
            fs::write(pair.local.join("Old/a"), b"two")?;
        }
        let before = pair.tree()?;
        assert_eq!(pair.lists(&listed)?, [0; 0]);
        assert_eq!(pair.tree()?, before);
        let stays = [("Old/a".into(), Reason::Edited)];
        assert_eq!(kept(&mut pair)?, stays, "{replaced}");
    }
    for name in ["a", "A"] {
        let mut pair = Pair::with(&[A, B])?;
        fs::write(pair.local.join("New").join(name), b"mine")?;
        let before = pair.tree()?;
        assert_eq!(pair.lists(&listed)?, [0; 0]);
        assert_eq!(pair.tree()?, before);
        let stays = [("Old/a".into(), Reason::NameTaken)];
        assert_eq!(kept(&mut pair)?, stays);
        fs::remove_file(pair.local.join("New").join(name))?;
        pair.lists(&listed)?;
        assert_eq!(pair.tree()?, tree(&[("New/a", "one"), ("Old/b", "other")]));
    }
    Ok(())
}

#[test]
fn a_reversal_at_the_rename_leaves_the_file_and_moves_its_sibling() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    let listed = [(2, NEW, "a", &b"one"[..]), (3, NEW, "b", b"other")];
    pair.catalog = library(&listed)?;
    pair.check_moves()?;
    let source = pair.source()?;
    let heard = std::cell::Cell::new(false);
    pair.profile.survey_with_pending(
        7,
        "films",
        &source,
        |id| id == 2 && heard.get(),
        || Ok(source.clone()),
        |at| {
            if at == Boundary::Moving {
                heard.set(true);
            }
            Ok(())
        },
    )?;
    assert!(heard.get());
    assert_eq!(pair.tree()?, tree(&[("New/b", "other"), ("Old/a", "one")]));
    assert_eq!(pair.place(2)?, PathBuf::from("Old/a"));
    assert_eq!(pair.place(3)?, PathBuf::from("New/b"));
    assert!(pair.lists(&[A, listed[1]])?.is_empty());
    Ok(())
}

#[test]
fn a_reversal_after_rename_follows_the_recorded_move_back() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    pair.catalog = library(&[(2, NEW, "a", b"one"), B])?;
    pair.check_moves()?;
    let source = pair.source()?;
    let heard = std::cell::Cell::new(false);
    pair.profile.survey_with_pending(
        7,
        "films",
        &source,
        |id| id == 2 && heard.get(),
        || Ok(source.clone()),
        |at| {
            if at == Boundary::Moved {
                heard.set(true);
            }
            Ok(())
        },
    )?;
    assert!(heard.get());
    assert_eq!(pair.place(2)?, PathBuf::from("New/a"));
    assert!(pair.lists(&[A, B])?.is_empty());
    assert_eq!(pair.place(2)?, PathBuf::from("Old/a"));
    assert_eq!(pair.tree()?, tree(&[("Old/a", "one"), ("Old/b", "other")]));
    Ok(())
}

#[test]
fn a_hint_during_removal_confirmation_keeps_the_receipt() -> io::Result<()> {
    for boundary in [Boundary::ConfirmingRemoval, Boundary::Recording] {
        let mut pair = Pair::with(&[A, B])?;
        fs::remove_file(pair.local.join("Old/a"))?;
        let source = pair.source()?;
        let heard = std::cell::Cell::new(false);
        let survey = pair.profile.survey_with_pending(
            7,
            "films",
            &source,
            |id| id == 2 && heard.get(),
            || Ok(source.clone()),
            |at| {
                if at == boundary {
                    heard.set(true);
                }
                Ok(())
            },
        )?;
        assert!(heard.get());
        assert!(survey.removed.is_none(), "{boundary:?}");
        let last = pair.profile.journal.last_download(&pair.key()?, 2).unwrap();
        assert!(!last.is_removed());
        assert!(pair.survey_once()?.removed.is_some());
    }
    Ok(())
}

#[test]
fn a_change_just_before_the_move_wins() -> io::Result<()> {
    let listed = [(2, NEW, "a", &b"one"[..]), B];
    for taken in [false, true] {
        let mut pair = Pair::with(&[A, B])?;
        pair.lists(&[A, B])?;
        pair.catalog = library(&listed)?;
        let (source, local) = (pair.source()?, pair.local.clone());
        assert!(pair.survey_once()?.checking);
        pair.profile.reads.wait_idle();
        let read = || Ok(source.clone());
        pair.profile.survey(7, "films", &source, read, |at| {
            if at == Boundary::Moving {
                let path = if taken { "New/a" } else { "Old/a" };
                fs::write(local.join(path), b"two")?;
            }
            Ok(())
        })?;
        let mut files = tree(&[("Old/a", if taken { "one" } else { "two" })]);
        files.extend(tree(&[("Old/b", "other")]));
        if taken {
            files.insert(0, ("New/a".into(), "two".into()));
        }
        assert_eq!(pair.tree()?, files);
        assert_eq!(pair.place(2)?, PathBuf::from("Old/a"));
    }
    Ok(())
}

#[test]
fn a_crash_during_a_move_loses_nothing() -> io::Result<()> {
    for stop in [Boundary::Moving, Boundary::Moved, Boundary::Recording] {
        let c = (4, OLD, "c", &b"third"[..]);
        let mut pair = Pair::with(&[A, B, c])?;
        let listed = [
            (2, OLD, "b", &b"one"[..]),
            (3, OLD, "c", b"other"),
            (4, NEW, "a", b"third"),
        ];
        pair.catalog = library(&listed)?;
        for skip in 0..3 {
            let source = pair.source()?;
            pair.check_moves()?;
            let mut left = skip;
            let _ = pair.profile.survey(
                7,
                "films",
                &source,
                || Ok(source.clone()),
                |at| match at == stop {
                    true if left == 0 => Err(io::Error::other("crash")),
                    same => {
                        left -= i32::from(same);
                        Ok(())
                    }
                },
            );
            pair = pair.reopen()?;
        }
        assert_eq!(pair.lists(&listed)?, [0; 0], "{stop:?}");
        let files = [("New/a", "third"), ("Old/b", "one"), ("Old/c", "other")];
        assert_eq!(pair.tree()?, tree(&files));
        assert_eq!(pair.actions()?, []);
        pair.reopen()?;
    }
    Ok(())
}

#[test]
fn many_files_move_in_steps() -> io::Result<()> {
    const MOVES: usize = super::super::super::moves::MOVES;
    let names: Vec<_> = (0..MOVES + 4).map(|at| format!("{at:03}")).collect();
    let list = |folder| -> Vec<(u64, u64, &str, &[u8])> {
        let files = (100..).zip(&names);
        files
            .map(|(id, name)| (id, folder, name.as_str(), &b"same"[..]))
            .collect()
    };
    let mut pair = Pair::with(&[])?;
    pair.lists(&list(OLD))?;
    let mut listed = list(NEW);
    listed.push((5, OLD, names.last().expect("a name"), b"new file"));
    pair.catalog = library(&listed)?;
    let source = pair.source()?;
    let (mut found, mut next) = (Vec::new(), Vec::new());
    let attempts = pair.profile.reads.attempts();
    assert!(pair.survey_once()?.checking);
    pair.profile.reads.wait_idle();
    for _ in 0..3 {
        let read = || Ok(source.clone());
        let survey = pair.profile.survey(7, "films", &source, read, |_| Ok(()))?;
        next.push(Vec::from(survey.next));
        found.push((fs::read_dir(pair.local.join("New"))?.count(), survey.again));
    }
    let all = names.len();
    assert_eq!(pair.profile.reads.attempts(), attempts + all);
    assert_eq!(found, [(MOVES, true), (all, true), (all, false)]);
    assert_eq!(next[0], [], "the name is not free yet");
    assert_eq!(next[2], [Next::Download(5)]);
    assert_eq!(pair.lists(&listed)?, [5]);
    let path = pair.local.join("Old").join(names.last().expect("a name"));
    assert_eq!(fs::read(path)?, b"new file");
    Ok(())
}

#[test]
fn a_moved_file_keeps_its_removal_its_new_id_and_its_wish() -> io::Result<()> {
    let moved = [(2, NEW, "a", &b"one"[..]), B];
    let mut pair = Pair::with(&[A, B])?;
    fs::remove_file(pair.local.join("Old/a"))?;
    pair.lists(&[A, B])?;
    assert_eq!(pair.lists(&moved)?, [0; 0], "a deleted file stays deleted");
    pair.restore(2)?;
    assert_eq!(pair.lists(&moved)?, [2]);
    assert_eq!(pair.tree()?, tree(&[("New/a", "one"), ("Old/b", "other")]));

    let mut pair = Pair::with(&[A, B])?;
    let renewed = [(12, NEW, "a", &b"second"[..]), B];
    pair.lists(&renewed)?;
    let files = [("New/a", "second"), ("Old/a", "one"), ("Old/b", "other")];
    assert_eq!(
        pair.tree()?,
        tree(&files),
        "a new ID elsewhere is another file"
    );
    Ok(())
}

fn changed(path: &std::path::Path) -> io::Result<SystemTime> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path)?;
    let nanos = |value: i64| u64::try_from(value).expect("a time after 1970");
    Ok(SystemTime::UNIX_EPOCH
        + Duration::from_secs(nanos(meta.ctime()))
        + Duration::from_nanos(nanos(meta.ctime_nsec())))
}

/// The folder keeps its inode here, as if a new one got the inode of a deleted one. It is also what
/// Sync sees when the clock was set back and only the file moved.
#[test]
fn a_new_version_arrives_in_a_younger_folder_and_the_moved_copy_stays() -> io::Result<()> {
    for id in [2, 9] {
        for to in ["z", "New/z"] {
            let case = format!("{id} {to}");
            let mut pair = Pair::with(&[A, B])?;
            pair.rename("Old/a", to)?;
            let (copy, inode) = (pair.local.join(to), pair.inode(to)?);
            BORN.set(Some(Some(changed(&copy)? + Duration::from_nanos(1))));
            for bytes in ["second", "the third"] {
                let listed = [(id, OLD, "a", bytes.as_bytes()), B];
                assert_eq!(pair.lists(&listed)?, [id], "{case}");
                pair = pair.reopen()?;
                assert_eq!(pair.lists(&listed)?, [0; 0], "{case}");
                assert_eq!(pair.actions()?, [], "{case}");
                let mut files = tree(&[("Old/a", bytes), ("Old/b", "other"), (to, "one")]);
                files.sort();
                assert_eq!(pair.tree()?, files, "{case}");
                assert_eq!(pair.inode(to)?, inode, "{case}");
            }
            fs::remove_file(pair.local.join("Old/a"))?;
            assert_eq!(pair.lists(&[(id, OLD, "a", b"the third"), B])?, [0; 0]);
            assert_eq!(fs::read(&copy)?, b"one", "{case}");
            BORN.set(None);
        }
    }
    Ok(())
}

#[test]
fn a_new_version_waits_unless_the_folder_is_surely_younger() -> io::Result<()> {
    const STEP: Duration = Duration::from_millis(1);
    for case in ["real", "missing", "equal", "older", "mode", "times", "link"] {
        for id in [2, 9] {
            let mut pair = Pair::with(&[A, B])?;
            pair.rename("Old/a", "New/z")?;
            let copy = pair.local.join("New/z");
            let moved = changed(&copy)?;
            BORN.set(match case {
                "real" => None,
                "missing" => Some(None),
                "equal" => Some(Some(moved)),
                "older" => Some(Some(moved - STEP)),
                _ => Some(Some(moved + STEP)),
            });
            let started = std::time::Instant::now();
            while matches!(case, "mode" | "times") && changed(&copy)? <= moved + STEP {
                assert!(started.elapsed() < Duration::from_secs(10), "{case}");
                std::thread::sleep(STEP);
                match case {
                    "mode" => fs::set_permissions(&copy, fs::Permissions::from_mode(0o600))?,
                    _ => fs::File::open(&copy)?.set_modified(SystemTime::UNIX_EPOCH)?,
                }
            }
            if case == "link" {
                fs::hard_link(&copy, pair.local.join("New/y"))?;
            }
            let before = pair.tree()?;
            let listed = [(id, OLD, "a", &b"second"[..]), B];
            assert_eq!(pair.lists(&listed)?, [0; 0], "{case} {id}");
            assert_eq!(pair.tree()?, before, "{case} {id}");
            BORN.set(None);
            fs::remove_dir_all(pair.local.join("New"))?;
            fs::create_dir(pair.local.join("New"))?;
            assert_eq!(pair.lists(&listed)?, [id], "{case} {id}");
        }
    }
    Ok(())
}

/// Act as if the folder of a moved file was created again and got its old inode.
fn younger(pair: &Pair, copy: &str) -> io::Result<()> {
    let changed = changed(&pair.local.join(copy))?;
    BORN.set(Some(Some(changed + Duration::from_nanos(1))));
    Ok(())
}

#[test]
fn a_moved_file_without_a_new_version_never_counts_as_deleted() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    pair.rename("Old/a", "New/z")?;
    younger(&pair, "New/z")?;
    let files = tree(&[("New/z", "one"), ("Old/b", "other")]);
    for _ in 0..2 {
        assert_eq!(pair.lists(&[A, B])?, [0; 0]);
        let survey = pair.survey_once()?;
        assert!(survey.removed.is_none() && survey.kept.is_empty());
        let tally = survey.tally.expect("the numbers");
        assert_eq!((tally.total, tally.deleted, tally.blocked), (2, 0, 0));
        assert!(tally.missing.is_empty());
        let error = pair.restore(2).unwrap_err().to_string();
        assert!(error.contains("can be restored"), "{error}");
        assert_eq!(pair.tree()?, files);
        pair = pair.reopen()?;
    }
    assert_eq!(pair.lists(&[(2, OLD, "a", b"second"), B])?, [2]);
    BORN.set(None);
    Ok(())
}

#[test]
fn a_new_version_in_a_younger_folder_is_never_a_problem_first() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    pair.rename("Old/a", "New/z")?;
    younger(&pair, "New/z")?;
    pair.lists(&[A, B])?;
    pair.catalog = library(&[(2, OLD, "a", b"second"), B])?;
    let survey = pair.survey_once()?;
    assert!(survey.removed.is_some());
    assert_eq!(survey.kept, []);
    let tally = survey.tally.expect("the numbers");
    assert_eq!(tally.blocked, 0);
    assert_eq!(tally.missing.keys().copied().collect::<Vec<_>>(), [2]);
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    BORN.set(None);
    Ok(())
}

#[test]
fn a_file_moved_on_both_sides_waits_also_in_a_younger_folder() -> io::Result<()> {
    for (folder, name, read) in [(OLD, "c", true), (NEW, "a", true), (NEW, "a", false)] {
        let case = format!("{folder} {name} {read}");
        let mut pair = Pair::with(&[A, B])?;
        pair.rename("Old/a", "z")?;
        if read {
            pair.lists(&[A, B])?;
        }
        younger(&pair, "z")?;
        let listed = [(2, folder, name, &b"second"[..]), B];
        assert_eq!(pair.lists(&listed)?, [0; 0], "{case}");
        assert_eq!(pair.tree()?, tree(&[("Old/b", "other"), ("z", "one")]));
        let kept = pair.survey_once()?.kept;
        let kept: Vec<_> = kept.iter().map(|kept| &kept.reason).collect();
        assert_eq!(kept, [&Reason::Elsewhere], "{case}");
        BORN.set(None);
    }
    Ok(())
}

/// Only some file systems, such as ext4 and XFS, use an inode again.
#[cfg(target_os = "linux")]
#[test]
fn a_new_version_arrives_in_a_folder_with_a_used_inode() -> io::Result<()> {
    let mut pair = Pair::with(&[A])?;
    pair.rename("Old/a", "New/z")?;
    let (folder, old) = (pair.local.join("Old"), pair.inode("Old")?);
    std::thread::sleep(Duration::from_millis(50));
    fs::remove_dir(&folder)?;
    let mut held = Vec::new();
    for _ in 0..100 {
        fs::create_dir(&folder)?;
        if pair.inode("Old")? == old {
            break;
        }
        held.push(fs::File::open(&folder)?);
        fs::remove_dir(&folder)?;
    }
    if !folder.exists() {
        eprintln!("This file system did not use the inode again.");
        return Ok(());
    }
    if fs::metadata(&folder)?.created().is_err() {
        eprintln!("This file system has no birth time, so Sync waits.");
        return Ok(());
    }
    assert_eq!(pair.lists(&[(2, OLD, "a", b"second")])?, [2]);
    let files = tree(&[("New/z", "one"), ("Old/a", "second")]);
    assert_eq!(pair.tree()?, files);
    Ok(())
}
