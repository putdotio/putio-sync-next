//! What must stop a record or a file from taking another place.

use super::moved::{A, B, NEW, OLD, kept, library, tree};
use super::renewed::{complete, entry};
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
    pair.catalog = library(&[(2, OLD, "c", b"one"), B])?;
    assert!(pair.look()?.checking, "renamed on put.io");
    pair.profile.reads.wait_idle();
    pair.look()?;
    assert_eq!(pair.tree()?, tree(&[("Old/b", "other"), ("Old/c", "one")]));

    for (exists, bytes) in [(true, &b"one"[..]), (false, b"one"), (false, b"second")] {
        let mut pair = Pair::with(&[A, B])?;
        pair.touch("Old/a")?;
        if !exists {
            fs::remove_dir(pair.local.join("New"))?;
        }
        pair.catalog = library(&[(2, NEW, "a", bytes), B])?;
        assert!(pair.look()?.checking, "moved on put.io, {exists}");
        pair.profile.reads.wait_idle();
        pair.look()?;
        assert_eq!(pair.tree()?, tree(&[("New/a", "one"), ("Old/b", "other")]));
    }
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
fn an_earlier_profile_keeps_its_records_and_its_wishes() -> io::Result<()> {
    for earlier in [6, 7] {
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
        let set = format!("PRAGMA user_version={earlier}");
        assert_eq!(version(&pair, &set), earlier);
        pair = pair.reopen()?;
        assert_eq!(version(&pair, ""), 8);
        assert_eq!(pair.lists(&[A, B])?, [2]);
        assert_eq!(pair.tree()?, tree(&[("Old/a", "one"), ("Old/b", "other")]));
        pair.reopen()?;
    }
    Ok(())
}

#[test]
fn a_step_creates_folders_only_for_its_own_files() -> io::Result<()> {
    const MOVES: usize = super::super::super::moves::MOVES;
    let ids = 100..104 + MOVES as u64;
    let list = |moved: bool| {
        let old = [entry(OLD, 0, "Old", None)];
        let new = ids
            .clone()
            .map(|id| entry(id + 500, 0, &format!("New {id}"), None));
        let files = ids.clone().map(|id| {
            let folder = if moved { id + 500 } else { OLD };
            entry(id, folder, &format!("f{id}"), Some(b"same"))
        });
        complete(old.into_iter().chain(new).chain(files))
    };
    let mut pair = Pair::new(&[])?;
    pair.catalog = list(false)?;
    pair.follow_all(|_| b"same")?;
    pair.catalog = list(true)?;
    let folders = |pair: &Pair| io::Result::Ok(fs::read_dir(&pair.local)?.count());
    let before = folders(&pair)?;
    assert!(pair.look()?.again);
    assert_eq!(folders(&pair)? - before, MOVES);
    assert!(pair.look()?.again);
    assert_eq!(folders(&pair)? - before, MOVES + 4);
    assert!(!pair.look()?.again);
    Ok(())
}

#[test]
fn a_moved_file_with_a_new_id_is_checked_again_at_once() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    pair.catalog = library(&[(12, OLD, "a", b"one"), B])?;
    assert!(pair.look()?.again, "its new ID was recorded");
    assert!(!pair.look()?.again);
    let request = {
        pair.catalog = library(&[(12, OLD, "a", b"second"), B])?;
        pair.request(12)?
    };
    pair = pair.reopen()?;
    pair.catalog = library(&[(12, NEW, "a", b"one"), B])?;
    assert!(pair.look()?.again, "its unfinished download was dropped");
    assert_eq!(
        pair.profile.operation(7, &request)?.outcome,
        Outcome::Dropped
    );
    pair.look()?;
    assert_eq!(pair.place(12)?, PathBuf::from("New/a"));
    Ok(())
}

#[test]
fn a_hard_link_and_a_folder_in_the_way_give_a_reason() -> io::Result<()> {
    let listed = [(2, NEW, "a", &b"one"[..]), B];
    let mut pair = Pair::with(&[A, B])?;
    fs::hard_link(pair.local.join("Old/a"), pair.private("second"))?;
    assert_eq!(pair.lists(&listed)?, [0; 0]);
    assert_eq!(kept(&mut pair)?, [("Old/a".into(), Reason::Linked)]);
    assert!(!pair.look()?.checking, "nothing can read it");

    let mut pair = Pair::with(&[A, B])?;
    fs::remove_dir(pair.local.join("New"))?;
    fs::write(pair.local.join("new"), b"mine")?;
    assert_eq!(pair.lists(&listed)?, [0; 0]);
    assert_eq!(kept(&mut pair)?, [("Old/a".into(), Reason::FolderTaken)]);
    assert_eq!(fs::read(pair.local.join("new"))?, b"mine");
    Ok(())
}

#[test]
fn a_file_never_moves_to_an_excluded_or_unusable_name() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    let films = format!("{}exclude = ['New/a']\n", pair.films());
    pair.configure(&films)?;
    let before = pair.tree()?;
    assert_eq!(pair.lists(&[(2, NEW, "a", b"one"), B])?, [0; 0]);
    assert_eq!(pair.tree()?, before);
    let long = "n".repeat(300);
    assert_eq!(pair.lists(&[(2, NEW, &long, b"one"), B])?, [0; 0]);
    assert_eq!(pair.tree()?, before);
    assert_eq!(kept(&mut pair)?, [("Old/a".into(), Reason::Unusable)]);
    Ok(())
}

/// Somebody changes a file after the scan, before or after its last check. It stays where it is.
#[test]
fn a_file_changed_just_before_its_move_stays() -> io::Result<()> {
    for (replaced, same) in [(false, false), (false, true), (true, true)] {
        for (late, name) in [(true, "a"), (false, "b")] {
            if late && same && !replaced {
                continue; // The rename itself hides the only trace of such an edit.
            }
            let mut pair = Pair::with(&[A, B])?;
            pair.lists(&[A, B])?;
            let path = pair.local.join("Old").join(name);
            let modified = fs::metadata(&path)?.modified()?;
            let listed = [(2, NEW, "a", &b"one"[..]), (3, NEW, "b", b"other")];
            pair.catalog = library(&listed)?;
            let source = pair.source()?;
            let read = || Ok(source.clone());
            let other = pair.private("other");
            let bytes: &[u8] = match (same, late) {
                (true, true) => b"two",
                (true, false) => b"third",
                (false, _) => b"longer than before",
            };
            let mut moves = 0;
            pair.profile.survey(7, "films", &source, read, |at| {
                if at == Boundary::Moving {
                    moves += 1;
                    let target = if replaced { &other } else { &path };
                    if moves == 1 {
                        fs::write(target, bytes)?;
                    }
                    if moves == 1 && same {
                        let file = File::options().write(true).open(target)?;
                        file.set_modified(modified)?;
                    }
                    if moves == 1 && replaced {
                        fs::rename(&other, &path)?;
                    }
                }
                Ok(())
            })?;
            assert_eq!(moves, 2);
            assert_eq!(fs::read(&path)?, bytes, "{replaced} {same} {late}");
            assert!(!pair.local.join("New").join(name).exists());
            let moved = if late { "New/b" } else { "New/a" };
            assert!(pair.local.join(moved).exists());
        }
    }
    Ok(())
}

/// A download of a newer version still runs when put.io moves the file.
#[test]
fn a_file_with_a_running_download_moves_after_it() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    pair.catalog = library(&[(2, OLD, "a", b"second"), B])?;
    let request = pair.request(2)?;
    let fetched = pair.fetch(&request, b"second")?;
    let listed = [(2, NEW, "a", &b"second"[..]), B];
    pair.catalog = library(&listed)?;
    pair.look()?;
    assert_eq!(pair.place(2)?, PathBuf::from("Old/a"));
    assert_eq!(pair.tree()?, tree(&[("Old/a", "one"), ("Old/b", "other")]));
    let _ = pair.publish(fetched);
    pair.lists(&listed)?;
    let files = tree(&[("New/a", "second"), ("Old/b", "other")]);
    assert_eq!(pair.tree()?, files);
    pair.reopen()?;
    Ok(())
}

/// The user moved the file to its new place, where this computer needs another name for it.
#[test]
fn a_file_at_its_new_place_never_gives_a_reason() -> io::Result<()> {
    let mut pair = Pair::with(&[A, B])?;
    let mapped = crate::filenames::local_name("a?").expect("a name");
    assert_ne!(mapped, "a?");
    pair.rename("Old/a", &format!("New/{mapped}"))?;
    pair.catalog = library(&[(2, NEW, "a?", b"one"), B])?;
    assert_eq!(pair.look()?.kept, []);
    pair.profile.reads.wait_idle();
    assert_eq!(pair.look()?.kept, []);
    assert_eq!(pair.place(2)?, PathBuf::from("New").join(mapped));
    Ok(())
}

/// Another file gets the name of one that must be read before it can move.
#[test]
fn a_new_file_waits_for_the_name_of_an_unread_one() -> io::Result<()> {
    let listed = [
        (2, NEW, "a", &b"one"[..]),
        (3, OLD, "b", b"other"),
        (5, OLD, "a", b"new"),
    ];
    let mut pair = Pair::with(&[A, B])?;
    pair.touch("Old/a")?;
    pair.catalog = library(&listed)?;
    assert_eq!(pair.look()?.next.len(), 0);
    pair.profile.reads.wait_idle();
    assert_eq!(pair.lists(&listed)?, [5]);
    let files = [("New/a", "one"), ("Old/a", "new"), ("Old/b", "other")];
    assert_eq!(pair.tree()?, tree(&files));
    assert_eq!(pair.place(5)?, PathBuf::from("Old/a"));
    Ok(())
}
