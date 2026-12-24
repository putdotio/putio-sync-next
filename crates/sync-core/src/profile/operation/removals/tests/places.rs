//! What must stop a record or a file from taking another place.

use super::moved::{A, B, NEW, OLD, kept, library, tree};
use super::*;
use crate::filenames::Mapping;
use crate::folders::{Reason, Successor};
use crate::planner::Action;
use std::fs::{self, File};

impl Pair {
    fn look(&mut self) -> io::Result<super::super::Survey> {
        let source = self.source()?;
        let read = || Ok(source.clone());
        self.profile.survey(7, "films", &source, read, |_| Ok(()))
    }

    /// Give a file another time, so that its bytes must be read again.
    fn touch(&self, path: &str) -> io::Result<()> {
        let file = File::options().write(true).open(self.local.join(path))?;
        file.set_modified(SystemTime::UNIX_EPOCH)
    }
}

#[test]
fn a_file_moved_to_a_third_folder_keeps_its_record() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    pair.rename("Old/a", "a")?;
    for bytes in [&b"one"[..], b"second"] {
        assert_eq!(pair.lists(&[(2, NEW, "a", bytes), B])?, [0; 0]);
        assert_eq!(pair.place(2)?, PathBuf::from("Old/a"));
        assert_eq!(pair.tree()?, tree(&[("Old/b", "other"), ("a", "one")]));
        pair = pair.reopen()?;
    }
    Ok(())
}

#[test]
fn a_survey_waits_for_the_bytes_of_every_moved_file() -> io::Result<()> {
    let traded = [(2, OLD, "b", &b"one"[..]), (3, OLD, "a", b"other")];
    let mut pair = Pair::with(&[A, B])?;
    pair.rename("Old/a", "spare")?;
    pair.rename("Old/b", "Old/a")?;
    pair.rename("spare", "Old/b")?;
    pair.catalog = library(&traded)?;
    assert!(pair.look()?.checking, "traded on both sides");
    pair.profile.reads.wait_idle();
    assert!(!pair.look()?.checking);
    assert_eq!(pair.place(2)?, PathBuf::from("Old/b"));

    let mut pair = Pair::with(&[A, B])?;
    pair.touch("Old/a")?;
    pair.touch("Old/b")?;
    pair.catalog = library(&traded)?;
    assert!(pair.look()?.checking, "traded on put.io");
    pair.profile.reads.wait_idle();
    assert!(!pair.look()?.checking);
    assert_eq!(kept(&mut pair)?.len(), 2);

    let mut pair = Pair::with(&[A, B])?;
    pair.touch("Old/a")?;
    pair.catalog = library(&[(2, NEW, "a", b"one"), B])?;
    assert!(pair.look()?.checking, "moved on put.io");
    pair.profile.reads.wait_idle();
    pair.look()?;
    assert_eq!(pair.tree()?, tree(&[("New/a", "one"), ("Old/b", "other")]));
    Ok(())
}

#[test]
fn a_folder_made_again_with_its_files_keeps_getting_new_versions() -> io::Result<()> {
    for restart in [false, true] {
        let mut pair = Pair::with(&[A, B])?;
        fs::create_dir(pair.local.join("copy"))?;
        for name in ["a", "b"] {
            pair.rename(&format!("Old/{name}"), &format!("copy/{name}"))?;
        }
        fs::remove_dir(pair.local.join("Old"))?;
        pair.rename("copy", "Old")?;
        if restart {
            assert_eq!(pair.lists(&[A, B])?, [0; 0]);
            pair = pair.reopen()?;
        }
        assert_eq!(pair.lists(&[(2, OLD, "a", b"second"), B])?, [2]);
        assert_eq!(
            pair.tree()?,
            tree(&[("Old/a", "second"), ("Old/b", "other")])
        );
        assert_eq!(pair.actions()?, []);
        pair.reopen()?;
    }

    let mut pair = Pair::with(&[A, B])?;
    let recorded = pair.key()?;
    let folder = |pair: &Pair| {
        let op = pair.profile.journal.last_download(&recorded, 2);
        op.expect("a record").identity
    };
    let before = folder(&pair);
    fs::create_dir(pair.local.join("copy"))?;
    pair.rename("Old/a", "copy/a")?;
    fs::remove_dir_all(pair.local.join("Old"))?;
    pair.rename("copy", "Old")?;
    fs::write(pair.local.join("Old/a"), b"two")?;
    pair.lists(&[A, B])?;
    assert_eq!(folder(&pair), before, "an edited file is not recorded");
    Ok(())
}

#[test]
fn two_files_never_take_one_name() -> io::Result<()> {
    let listed = [(2, NEW, "z", &b"one"[..]), (3, NEW, "Z", b"other")];
    let mut pair = Pair::with(&[A, B])?;
    pair.lists(&listed)?;
    assert_eq!(kept(&mut pair)?, [("Old/b".into(), Reason::NameTaken)]);
    assert_eq!(pair.tree()?, tree(&[("New/z", "one"), ("Old/b", "other")]));

    let mut pair = Pair::with(&[A, (3, OLD, "b", b"one")])?;
    fs::remove_file(pair.local.join("Old/a"))?;
    pair.rename("Old/b", "New/z")?;
    let inode = pair.inode("New/z")?;
    pair = pair.reuse(2, inode)?;
    let listed = [(2, NEW, "z", &b"one"[..]), (3, NEW, "Z", b"one")];
    pair.lists(&listed)?;
    assert_eq!(pair.actions()?, [("New/Z-3".into(), Action::Download)]);
    assert_eq!(pair.place(2)?, PathBuf::from("New/z"));
    assert_eq!(pair.place(3)?, PathBuf::from("Old/b"));
    pair.reopen()?;
    Ok(())
}

#[test]
fn a_file_with_a_running_download_keeps_its_name() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    pair.catalog = library(&[(2, OLD, "a", b"second"), B])?;
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    let request = pair.request(2)?;
    let fetched = pair.fetch(&request, b"second")?;
    fs::remove_file(pair.local.join("Old/a"))?;
    pair.rename("Old/b", "Old/a")?;
    let listed = [(2, NEW, "a", &b"second"[..]), (3, OLD, "a", b"other")];
    pair.catalog = library(&listed)?;
    for _ in 0..2 {
        pair.survey()?;
        pair.profile.reads.wait_idle();
    }
    assert_eq!(pair.place(2)?, PathBuf::from("Old/a"));
    assert_eq!(pair.place(3)?, PathBuf::from("Old/b"));
    assert!(pair.publish(fetched).is_err(), "its file is gone");
    assert_eq!(pair.lists(&listed)?, [2]);
    assert_eq!(
        pair.tree()?,
        tree(&[("New/a", "second"), ("Old/a", "other")])
    );
    pair.reopen()?;
    Ok(())
}

#[test]
fn a_new_version_waits_until_the_old_one_moved() -> io::Result<()> {
    let c = (4, NEW, "c", &b"third"[..]);
    let mut pair = Pair::with(&[A, c])?;
    fs::remove_dir_all(pair.local.join("New"))?;
    pair.catalog = library(&[(2, NEW, "a", b"second"), c])?;
    for _ in 0..2 {
        assert_eq!(pair.survey()?, [], "it stays, so nothing can replace it");
    }

    let mut pair = Pair::with(&[A, B])?;
    pair.touch("Old/a")?;
    let listed = [(2, NEW, "a", &b"second"[..]), B];
    pair.catalog = library(&listed)?;
    assert_eq!(pair.survey()?, []);
    pair.profile.reads.wait_idle();
    assert_eq!(pair.lists(&listed)?, [2]);
    assert_eq!(
        pair.tree()?,
        tree(&[("New/a", "second"), ("Old/b", "other")])
    );
    Ok(())
}

#[test]
fn a_two_way_folder_pair_reviews_a_moved_file() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    pair.rename("Old/a", "a")?;
    pair.lists(&[A, B])?;
    let films = pair.films().replace("'download'", "'two-way'");
    pair.configure(&films)?;
    pair.catalog = library(&[(2, 0, "a", b"second"), B])?;
    let found = pair.actions()?;
    assert!(found.contains(&("a".into(), Action::Conflict)), "{found:?}");
    Ok(())
}

#[test]
fn a_request_by_hand_sees_only_recorded_places() -> io::Result<()> {
    const HAND: &str = "0123456789abcdef0123456789abcdef";
    let listed = [(2, NEW, "a", &b"second"[..]), B];
    let mut pair = Pair::with(&[A, B])?;
    pair.rename("Old/a", "New/a")?;
    pair.catalog = library(&listed)?;
    pair.actions()?;
    pair.profile.reads.wait_idle();
    let (source, revision) = (pair.source()?, pair.profile.current()?.0);
    let profile = &mut pair.profile;
    let op = profile.prepare_local(&source, revision, "films", 2, HAND, |_| Ok(()));
    assert!(op.is_err(), "the new place is not recorded yet");
    assert_eq!(pair.lists(&listed)?, [2]);
    assert_eq!(
        pair.tree()?,
        tree(&[("New/a", "second"), ("Old/b", "other")])
    );
    pair.reopen()?;
    Ok(())
}

/// Only a drive that tells letter case apart can hold both files.
#[cfg(target_os = "linux")]
#[test]
fn a_file_that_is_still_there_keeps_its_name() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    pair.rename("Old/b", "Old/A")?;
    assert_eq!(pair.lists(&[(3, OLD, "A", b"other")])?, [0; 0]);
    let key = pair.key()?;
    let op = pair.profile.journal.last_download(&key, 2);
    assert!(!op.expect("a record").is_removed());
    assert_eq!(pair.place(3)?, PathBuf::from("Old/b"));
    Ok(())
}

#[test]
fn a_new_id_does_not_inherit_a_lost_name() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    fs::remove_file(pair.local.join("Old/a"))?;
    pair.lists(&[(3, OLD, "a", b"other")])?;
    let key = pair.key()?;
    let lost = |pair: &Pair, id| {
        let op = pair.profile.journal.last_download(&key, id);
        op.expect("a record").overtaken
    };
    assert!(lost(&pair, 2));
    pair.catalog = library(&[(3, OLD, "b", b"other"), (12, OLD, "a", b"one")])?;
    pair.look()?;
    assert!(!lost(&pair, 12));
    Ok(())
}

#[test]
fn a_moved_file_waits_while_a_neighbour_is_published() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    pair.catalog = library(&[A, (3, OLD, "b", b"better")])?;
    assert_eq!(pair.survey()?, [Next::Download(3)]);
    let request = pair.request(3)?;
    let fetched = pair.fetch(&request, b"better")?;
    pair.rename("Old/a", "Old/z")?;
    let listed = [(2, OLD, "z", &b"one"[..]), (3, OLD, "b", b"better")];
    pair.catalog = library(&listed)?;
    pair.actions()?;
    pair.profile.reads.wait_idle();
    assert!(matches!(pair.publish(fetched)?, Outcome::Committed(_)));
    assert_eq!(pair.place(2)?, PathBuf::from("Old/a"));
    assert_eq!(pair.lists(&listed)?, [0; 0]);
    assert_eq!(pair.place(2)?, PathBuf::from("Old/z"));
    pair.reopen()?;
    Ok(())
}

#[test]
fn a_wrong_release_of_a_name_is_refused() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    let key = pair.key()?;
    let known = |pair: &Pair, id| pair.profile.journal.last_download(&key, id);
    let (gone, op) = (
        known(&pair, 2).expect("a file"),
        known(&pair, 3).expect("a file"),
    );
    let next = Successor {
        from: 3,
        directory: op.directory.clone(),
        identity: op.identity.clone(),
        subfolder: op.subfolder.clone(),
        mapping: Mapping {
            id: 3,
            ..gone.mapping.clone()
        },
        file: op.receipt().expect("a file"),
        removed: false,
        over: Some(2),
        joined: false,
    };
    let ops = pair.profile.records(&key, vec![next])?;
    let changes: [&dyn Fn(&mut Operation); 5] = [
        &|op| op.outcome = Outcome::Recovered(op.receipt().expect("a file")),
        &|op| op.outcome = Outcome::Removed(ops[1].receipt().expect("a file")),
        &|op| op.mapping.local = "c".into(),
        &|op| op.directory.parent = NEW,
        &|op| op.identity = b"elsewhere".to_vec(),
    ];
    for (at, change) in changes.into_iter().enumerate() {
        let mut ops = ops.clone();
        change(&mut ops[0]);
        let before = pair.profile.journal.runtime()?;
        assert!(
            pair.profile.journal.follow(ops, &[], |_| Ok(())).is_err(),
            "{at}"
        );
        assert_eq!(pair.profile.journal.runtime()?, before);
    }
    pair.profile.journal.follow(ops.clone(), &[], |_| Ok(()))?;
    assert!(pair.profile.journal.follow(ops, &[], |_| Ok(())).is_err());
    pair.reopen()?;
    Ok(())
}

#[test]
fn a_version_six_profile_keeps_its_records_and_its_wishes() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    fs::remove_file(pair.local.join("Old/a"))?;
    pair.lists(&[A, B])?;
    pair.restore(2)?;
    let version = |pair: &Pair, set: &str| -> i64 {
        let journal = rusqlite::Connection::open(pair.private("runtime.sqlite"));
        let journal = journal.expect("a journal");
        journal.execute_batch(set).expect("a version");
        let version = journal.query_row("PRAGMA user_version", [], |row| row.get(0));
        version.expect("a version")
    };
    assert_eq!(version(&pair, "PRAGMA user_version=6"), 6);
    pair = pair.reopen()?;
    assert_eq!(version(&pair, ""), 8);
    assert_eq!(pair.lists(&[A, B])?, [2]);
    assert_eq!(pair.tree()?, tree(&[("Old/a", "one"), ("Old/b", "other")]));
    pair.reopen()?;
    Ok(())
}
