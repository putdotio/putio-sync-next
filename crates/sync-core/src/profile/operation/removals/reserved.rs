use super::super::moves::{RENAME_FAULT, RenameFault};
use super::tests::{Pair, listing};
use super::{Boundary, Listing};
use crate::folders::SurveyScan;
use std::fs;
use std::io;
use std::time::{Duration, Instant};

fn ready() -> io::Result<Pair> {
    let mut pair = Pair::new(&[(2, "old", b"one")])?;
    let request = pair.request(2)?;
    pair.complete(&request, b"one")?;
    pair.catalog = listing(&[(2, "new", b"one")])?;
    Ok(pair)
}

fn run(pair: &mut Pair, observe: impl FnMut(Boundary) -> io::Result<()>) -> io::Result<()> {
    run_pending(pair, |_| false, observe)
}

fn run_pending(
    pair: &mut Pair,
    pending: impl Fn(u64) -> bool,
    observe: impl FnMut(Boundary) -> io::Result<()>,
) -> io::Result<()> {
    let source = pair.source()?;
    run_source(pair, &source, pending, observe)
}

fn run_source(
    pair: &mut Pair,
    source: &super::Source,
    pending: impl Fn(u64) -> bool,
    mut observe: impl FnMut(Boundary) -> io::Result<()>,
) -> io::Result<()> {
    let mut scan = SurveyScan::default();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "scheduled move did not run");
        scan.bind(&source.catalog, "films");
        let listing = Listing {
            source,
            pending: &pending,
        };
        let result = pair.profile.survey_with(
            7,
            "films",
            listing,
            || Ok(source.clone()),
            &mut observe,
            Some(&mut scan),
        )?;
        if let Some(survey) = result {
            if survey.again {
                while pair.profile.move_wake().is_some() {
                    assert!(Instant::now() < deadline);
                    if let Some((_, _, result)) =
                        pair.profile.settle_move_with(Some(7), &mut observe)
                    {
                        result?;
                    } else {
                        std::thread::yield_now();
                    }
                }
                if pair.profile.unresolved_move(7, "films") {
                    continue;
                }
                return Ok(());
            }
            scan = SurveyScan::default();
            pair.profile.reads.wait_idle();
        }
        std::thread::yield_now();
    }
}

#[test]
fn scheduled_moves_share_comparisons_even_with_unrelated_files() -> io::Result<()> {
    let names: Vec<_> = (0..48).map(|i| format!("file-{i}")).collect();
    let files: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, name)| (i as u64 + 2, name.as_str(), name.as_bytes()))
        .collect();
    let mut pair = Pair::new(&files)?;
    for &(id, _, bytes) in &files {
        let request = pair.request(id)?;
        pair.complete(&request, bytes)?;
    }
    let targets: Vec<_> = (0..16).map(|i| format!("new-{i}")).collect();
    let mut renamed = files.clone();
    for (entry, name) in renamed.iter_mut().zip(&targets) {
        entry.1 = name;
    }
    pair.catalog = listing(&renamed)?;
    let source = pair.source()?;
    let (mut comparisons, mut submitted, mut replies) = (0, 0, 0);
    for expected in 1..=targets.len() {
        run_source(
            &mut pair,
            &source,
            |_| false,
            |at| {
                if at == Boundary::Compared {
                    comparisons += 1;
                }
                if at == Boundary::Moving {
                    assert_eq!(submitted, replies);
                    submitted += 1;
                }
                if at == Boundary::Moved {
                    replies += 1;
                }
                Ok(())
            },
        )?;
        assert_eq!(replies, expected);
    }
    for (i, target) in targets.iter().enumerate() {
        assert_eq!(fs::read(pair.local.join(target))?, names[i].as_bytes());
    }
    assert!(
        comparisons <= 3,
        "{comparisons} comparisons for {replies} moves"
    );
    Ok(())
}

#[test]
fn stop_and_relisting_each_require_a_new_comparison_between_moves() -> io::Result<()> {
    for stop in [true, false] {
        let mut pair = Pair::new(&[(2, "a", b"a"), (3, "b", b"b")])?;
        for (id, bytes) in [(2, b"a"), (3, b"b")] {
            let request = pair.request(id)?;
            pair.complete(&request, bytes)?;
        }
        pair.catalog = listing(&[(2, "c", b"a"), (3, "d", b"b")])?;
        let mut source = pair.source()?;
        run_source(&mut pair, &source, |_| false, |_| Ok(()))?;
        assert!(pair.profile.move_plan.is_some());
        if stop {
            pair.profile.stop(true)?;
            pair.profile.stop(false)?;
        } else {
            pair.catalog = listing(&[(2, "e", b"a"), (3, "f", b"b")])?;
            source = pair.source()?;
        }
        let mut compared = false;
        run_source(
            &mut pair,
            &source,
            |_| false,
            |at| {
                compared |= at == Boundary::Compared;
                if at == Boundary::Moving {
                    assert!(compared);
                }
                Ok(())
            },
        )?;
        assert!(compared);
    }
    Ok(())
}

fn two_moves(other_folder: bool) -> io::Result<Pair> {
    use crate::folders::{Catalog, Entry, FileId};
    let mut pair = Pair::new(&[(2, "a", b"a"), (3, "b", b"b")])?;
    for (id, bytes) in [(2, b"a"), (3, b"b")] {
        let request = pair.request(id)?;
        pair.complete(&request, bytes)?;
    }
    pair.catalog = if other_folder {
        let entries =
            [(2, 0, "c"), (90, 0, "d"), (3, 90, "file")].map(|(id, parent, name)| Entry {
                id: FileId::new(id),
                parent: FileId::new(parent),
                name: name.into(),
                directory: id == 90,
                version: match id {
                    2 => Some(crate::planner::Version::of(b"a")),
                    3 => Some(crate::planner::Version::of(b"b")),
                    _ => None,
                },
            });
        Catalog::new(7, entries)?.with_complete_trees(&[FileId::ROOT])?
    } else {
        listing(&[(2, "c", b"a"), (3, "d", b"b")])?
    };
    Ok(pair)
}

fn expect_recomparison(
    pair: &mut Pair,
    source: &super::Source,
    mut observe: impl FnMut(Boundary) -> io::Result<()>,
) -> io::Result<()> {
    let listing = Listing {
        source,
        pending: &|_| false,
    };
    let submitted =
        pair.profile
            .continue_moves("films", &listing, &|| Ok(source.clone()), &mut observe)?;
    if submitted {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline);
            if let Some((_, _, result)) = pair.profile.settle_move(Some(7)) {
                result?;
                break;
            }
            std::thread::yield_now();
        }
    }
    assert!(pair.profile.move_plan.is_none());
    assert!(!pair.profile.has_unresolved_moves());
    Ok(())
}

#[test]
fn a_folded_name_blocks_a_cached_file() -> io::Result<()> {
    // The trailing dot also exercises folding on case-insensitive volumes.
    for (name, when) in [
        ("D", Boundary::Compared),
        ("D", Boundary::Moved),
        ("d.", Boundary::Moving),
    ] {
        let mut pair = two_moves(false)?;
        let source = pair.source()?;
        let local = pair.local.join(name);
        run_source(
            &mut pair,
            &source,
            |_| false,
            |at| {
                if when != Boundary::Moving && at == when {
                    fs::write(&local, b"mine")?;
                }
                Ok(())
            },
        )?;
        // A further comparison can already have seen the early collision.
        if when != Boundary::Compared {
            assert!(pair.profile.move_plan.is_some());
        }
        assert_eq!(fs::read(pair.local.join("c"))?, b"a");
        expect_recomparison(&mut pair, &source, |at| {
            if when == Boundary::Moving && at == when {
                // Even a name added after the cached reservation must win.
                fs::write(&local, b"mine")?;
            }
            Ok(())
        })?;
        assert_eq!(fs::read(pair.local.join("b"))?, b"b");
        assert_eq!(fs::read(local)?, b"mine");
        fs::remove_file(pair.local.join(name))?;
        run_source(&mut pair, &source, |_| false, |_| Ok(()))?;
        assert_eq!(fs::read(pair.local.join("d"))?, b"b");
    }
    Ok(())
}

#[test]
fn a_different_folder_requires_a_new_comparison_before_creation() -> io::Result<()> {
    let mut pair = two_moves(true)?;
    let source = pair.source()?;
    run_source(&mut pair, &source, |_| false, |_| Ok(()))?;
    assert_eq!(fs::read(pair.local.join("c"))?, b"a");
    assert!(pair.profile.move_plan.is_none());
    fs::create_dir(pair.local.join("D"))?;
    expect_recomparison(&mut pair, &source, |_| Ok(()))?;
    assert_eq!(fs::read(pair.local.join("b"))?, b"b");
    assert!(!pair.local.join("d/file").try_exists()?);
    Ok(())
}

fn folder_moves(count: u64) -> io::Result<Pair> {
    use crate::folders::{Catalog, Entry, FileId};
    let tree = |folder: &str| {
        let dir = Entry {
            id: FileId::new(90),
            parent: FileId::ROOT,
            name: folder.into(),
            directory: true,
            version: None,
        };
        let files = (2..count + 2).map(|id| Entry {
            id: FileId::new(id),
            parent: FileId::new(90),
            name: id.to_string(),
            directory: false,
            version: Some(crate::planner::Version::of(id.to_string().as_bytes())),
        });
        Catalog::new(7, std::iter::once(dir).chain(files))?.with_complete_trees(&[FileId::ROOT])
    };
    let mut pair = Pair::new(&[])?;
    pair.catalog = tree("old")?;
    for id in 2..count + 2 {
        let request = pair.request(id)?;
        pair.complete(&request, id.to_string().as_bytes())?;
    }
    pair.catalog = tree("new")?;
    Ok(pair)
}

#[test]
fn a_folder_rename_reuses_only_sixteen_moves() -> io::Result<()> {
    let mut pair = folder_moves(17)?;
    let source = pair.source()?;
    for id in 2..=18 {
        let mut compared = false;
        run_source(
            &mut pair,
            &source,
            |_| false,
            |at| {
                compared |= at == Boundary::Compared;
                Ok(())
            },
        )?;
        assert_eq!(compared, id == 2 || id == 18);
        let moved = pair.local.join(format!("new/{id}"));
        assert_eq!(fs::read_to_string(moved)?, id.to_string());
    }
    Ok(())
}

#[test]
fn a_nested_marker_blocks_either_parent_of_a_cached_move() -> io::Result<()> {
    for folder in ["old", "new"] {
        let mut pair = folder_moves(2)?;
        let source = pair.source()?;
        run_source(&mut pair, &source, |_| false, |_| Ok(()))?;
        assert!(pair.profile.move_plan.is_some());
        let marker = pair.local.join(folder).join(".putio-sync-root");
        fs::write(marker, "0".repeat(32))?;
        expect_recomparison(&mut pair, &source, |_| Ok(()))?;
        assert_eq!(fs::read(pair.local.join("old/3"))?, b"3");
        assert!(!pair.local.join("new/3").try_exists()?);
    }
    Ok(())
}

#[test]
fn a_change_of_case_in_either_parent_invalidates_a_cached_move() -> io::Result<()> {
    for folder in ["old", "new"] {
        let mut pair = folder_moves(2)?;
        let source = pair.source()?;
        run_source(&mut pair, &source, |_| false, |_| Ok(()))?;
        assert!(pair.profile.move_plan.is_some());
        let original = pair.local.join(folder);
        let renamed = pair.local.join(folder.to_uppercase());
        fs::rename(&original, &renamed)?;
        expect_recomparison(&mut pair, &source, |_| Ok(()))?;
        fs::rename(&renamed, &original)?;
        assert_eq!(fs::read(pair.local.join("old/3"))?, b"3");
        assert!(!pair.local.join("new/3").try_exists()?);
        run_source(&mut pair, &source, |_| false, |_| Ok(()))?;
        assert_eq!(fs::read(pair.local.join("new/3"))?, b"3");
    }
    Ok(())
}

#[test]
fn a_replaced_destination_is_not_the_cached_folder() -> io::Result<()> {
    let mut pair = folder_moves(2)?;
    let source = pair.source()?;
    run_source(&mut pair, &source, |_| false, |_| Ok(()))?;
    assert!(pair.profile.move_plan.is_some());
    fs::rename(pair.local.join("new"), pair.local.join("saved"))?;
    fs::create_dir(pair.local.join("new"))?;
    expect_recomparison(&mut pair, &source, |_| Ok(()))?;
    assert!(fs::read_dir(pair.local.join("new"))?.next().is_none());
    assert_eq!(fs::read(pair.local.join("old/3"))?, b"3");
    Ok(())
}

#[test]
fn an_edited_cached_source_does_not_create_its_destination_folder() -> io::Result<()> {
    let mut pair = folder_moves(2)?;
    let source = pair.source()?;
    run_source(&mut pair, &source, |_| false, |_| Ok(()))?;
    assert!(pair.profile.move_plan.is_some());
    fs::rename(pair.local.join("new"), pair.local.join("saved"))?;
    fs::write(pair.local.join("old/3"), b"edited")?;
    expect_recomparison(&mut pair, &source, |_| Ok(()))?;
    assert!(!pair.local.join("new").try_exists()?);
    assert_eq!(fs::read(pair.local.join("old/3"))?, b"edited");
    Ok(())
}

fn nested() -> io::Result<Pair> {
    use crate::folders::{Catalog, Entry, FileId};
    let tree = |name: &str| {
        let entries = [(90, 0, "folder"), (2, 90, name)].map(|(id, parent, name)| Entry {
            id: FileId::new(id),
            parent: FileId::new(parent),
            name: name.into(),
            directory: id == 90,
            version: (id == 2).then(|| crate::planner::Version::of(b"one")),
        });
        Catalog::new(7, entries)?.with_complete_trees(&[FileId::ROOT])
    };
    let mut pair = Pair::new(&[])?;
    pair.catalog = tree("old")?;
    let request = pair.request(2)?;
    pair.complete(&request, b"one")?;
    pair.catalog = tree("new")?;
    Ok(pair)
}

#[test]
fn a_parent_replaced_after_reservation_cancels_without_renaming() -> io::Result<()> {
    let mut pair = nested()?;
    let folder = pair.local.join("folder");
    let saved = pair.local.join("saved");
    let result = run(&mut pair, |at| {
        if at == Boundary::Moving {
            fs::rename(&folder, &saved)?;
            fs::create_dir(&folder)?;
            fs::write(folder.join("old"), b"mine")?;
        }
        assert_ne!(at, Boundary::Moved);
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(fs::read(saved.join("old"))?, b"one");
    assert_eq!(fs::read(folder.join("old"))?, b"mine");
    assert!(!pair.reopen()?.profile.has_unresolved_moves());
    Ok(())
}

#[test]
fn a_pending_change_after_reservation_cancels_before_handoff() -> io::Result<()> {
    for id in [2, 90] {
        let mut pair = nested()?;
        let armed = std::cell::Cell::new(false);
        run_pending(
            &mut pair,
            |file| armed.get() && file == id,
            |at| {
                if at == Boundary::Moving {
                    armed.set(true);
                }
                assert_ne!(at, Boundary::Moved);
                Ok(())
            },
        )?;
        assert!(armed.get());
        assert_eq!(fs::read(pair.local.join("folder/old"))?, b"one");
        assert!(!pair.reopen()?.profile.has_unresolved_moves());
    }
    Ok(())
}

#[test]
fn even_permission_denied_on_a_remote_mount_cannot_release_a_claim() -> io::Result<()> {
    use rustix::io::Errno;
    for failure in [Errno::ACCESS, Errno::IO, Errno::NOSPC, Errno::DQUOT] {
        let mut pair = ready()?;
        RENAME_FAULT.set(Some(RenameFault::Remote(failure)));
        let error = run(&mut pair, |_| Ok(())).unwrap_err();
        assert_eq!(error.kind(), io::Error::from(failure).kind());
        assert_eq!(fs::read(pair.local.join("old"))?, b"one");
        assert!(!pair.local.join("new").exists());
        let mut pair = pair.reopen()?;
        let status = pair.profile.move_status(7, "films").unwrap();
        assert_eq!(status.state, crate::profile::MoveState::MissingReply);
        assert_eq!(status.from, std::path::Path::new("old"));
        assert_eq!(status.to, std::path::Path::new("new"));
        assert!(pair.profile.move_status(8, "films").is_none());
        assert!(pair.profile.move_status(7, "other").is_none());
        blocked(&mut pair)?;
    }
    Ok(())
}

#[test]
fn a_missing_reply_survives_another_pairs_settings_and_pause() -> io::Result<()> {
    use crate::folders::{Catalog, Entry, FileId};
    let catalog = |name: &str| {
        let items = [(1, 0, "Films"), (9, 0, "Other"), (2, 1, name)];
        Catalog::new(
            7,
            items.map(|(id, parent, name)| Entry {
                id: FileId::new(id),
                parent: FileId::new(parent),
                name: name.into(),
                directory: id != 2,
                version: (id == 2).then(|| crate::planner::Version::of(b"one")),
            }),
        )?
        .with_complete_trees(&[FileId::new(1), FileId::new(9)])
    };
    let mut pair = Pair::new(&[])?;
    pair.catalog = catalog("old")?;
    pair.configure("")?;
    let other = pair.local.with_file_name("other");
    fs::create_dir(&other)?;
    let films = pair.films().replace("remote = 0", "remote = 1");
    let config =
        format!("{films}[folders.7.pairs.other]\nlocal={other:?}\nremote=9\nmode='download'\n");
    pair.configure(&config)?;
    let request = pair.request(2)?;
    pair.complete(&request, b"one")?;
    pair.catalog = catalog("new")?;
    RENAME_FAULT.set(Some(RenameFault::Remote(rustix::io::Errno::IO)));
    assert!(run(&mut pair, |_| Ok(())).is_err());
    pair.configure(&format!("{config}download_limit_kib=1024\n"))?;
    for pause in [true, false] {
        let revision = pair.profile.current()?.0;
        pair.profile
            .pause(&pair.catalog, revision, "other", pause)?;
        pair = pair.reopen()?;
        assert!(pair.profile.unresolved_move(7, "films"));
        assert!(!pair.profile.unresolved_move(7, "other"));
    }
    let token = pair.profile.remove(None, "films")?.0.token.clone();
    assert!(pair.profile.apply_removal(&token, |_| Ok(())).is_err());
    assert_eq!(fs::read(pair.local.join("old"))?, b"one");
    Ok(())
}

#[test]
fn a_pending_change_to_the_previous_holder_cancels_handoff() -> io::Result<()> {
    let mut pair = Pair::new(&[(2, "old", b"one"), (3, "new", b"two")])?;
    for (id, bytes) in [(2, b"one"), (3, b"two")] {
        let request = pair.request(id)?;
        pair.complete(&request, bytes)?;
    }
    fs::remove_file(pair.local.join("new"))?;
    pair.catalog = listing(&[(2, "new", b"one")])?;
    let armed = std::cell::Cell::new(false);
    run_pending(
        &mut pair,
        |file| armed.get() && file == 3,
        |at| {
            if at == Boundary::Moving {
                armed.set(true);
            }
            assert_ne!(at, Boundary::Moved);
            Ok(())
        },
    )?;
    assert!(armed.get());
    assert_eq!(fs::read(pair.local.join("old"))?, b"one");
    assert!(!pair.reopen()?.profile.has_unresolved_moves());
    Ok(())
}

#[test]
fn confirmed_local_space_failures_release_both_names_for_retry() -> io::Result<()> {
    use rustix::io::Errno;
    for failure in [Errno::NOSPC, Errno::DQUOT, Errno::ACCESS] {
        let mut pair = ready()?;
        RENAME_FAULT.set(Some(RenameFault::Local(failure, |_| Ok(()))));
        run(&mut pair, |_| Ok(()))?;
        assert_eq!(fs::read(pair.local.join("old"))?, b"one");
        assert!(!pair.local.join("new").exists());
        assert!(!pair.profile.has_unresolved_moves());
        let mut pair = pair.reopen()?;
        assert!(!pair.profile.has_unresolved_moves());
        run(&mut pair, |_| Ok(()))?;
        assert_eq!(fs::read(pair.local.join("new"))?, b"one");
    }
    Ok(())
}

#[test]
fn a_local_space_error_does_not_release_changed_names() -> io::Result<()> {
    use rustix::io::Errno;
    for failure in [Errno::NOSPC, Errno::DQUOT] {
        for name in ["old", "new"] {
            let mut pair = ready()?;
            let change: fn(&std::path::Path) -> io::Result<()> = match name {
                "old" => |root| fs::write(root.join("old"), b"mine"),
                _ => |root| fs::write(root.join("new"), b"mine"),
            };
            RENAME_FAULT.set(Some(RenameFault::Local(failure, change)));
            let error = run(&mut pair, |_| Ok(())).unwrap_err();
            assert_eq!(error.kind(), io::Error::from(failure).kind());
            let mut pair = pair.reopen()?;
            blocked(&mut pair)?;
            assert_eq!(fs::read(pair.local.join(name))?, b"mine");
        }
    }
    Ok(())
}

#[test]
fn read_only_parent_prevents_submission_even_on_an_unknown_mount() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut pair = nested()?;
    let folder = pair.local.join("folder");
    // If submitted, this error would leave the outcome uncertain.
    RENAME_FAULT.set(Some(RenameFault::Remote(rustix::io::Errno::IO)));
    let result = run(&mut pair, |at| {
        if at == Boundary::Moving {
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o500))?;
        }
        Ok(())
    });
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;
    result?;
    assert_eq!(fs::read(folder.join("old"))?, b"one");
    assert!(!pair.reopen()?.profile.has_unresolved_moves());
    Ok(())
}

#[test]
fn denied_local_rename_releases_only_after_confirming_the_original() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut pair = nested()?;
    let folder = pair.local.join("folder");
    let result = run(&mut pair, |at| {
        if at == Boundary::Moving {
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o555))?;
        }
        Ok(())
    });
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;
    result?;
    assert_eq!(fs::read(folder.join("old"))?, b"one");
    assert!(!folder.join("new").exists());
    let mut pair = pair.reopen()?;
    assert!(!pair.profile.has_unresolved_moves());
    run(&mut pair, |_| Ok(()))?;
    assert_eq!(fs::read(folder.join("new"))?, b"one");
    Ok(())
}

fn blocked(pair: &mut Pair) -> io::Result<()> {
    assert!(pair.profile.unresolved_move(7, "films"));
    assert!(!pair.profile.unresolved_move(8, "films"));
    assert!(pair.profile.plan(&pair.catalog, "films").is_err());
    assert!(pair.survey().is_err());
    let revision = pair.profile.current()?.0;
    assert!(
        pair.profile
            .pause(&pair.catalog, revision, "films", true)
            .is_err()
    );
    assert!(pair.profile.set_limit(revision, 25, |_| Ok(())).is_err());
    pair.catalog = listing(&[(3, "OLD", b"replacement"), (4, "NEW", b"replacement")])?;
    for id in [3, 4] {
        assert!(pair.request(id).is_err());
    }
    Ok(())
}

#[test]
fn lost_reply_or_failed_record_keeps_the_claim_across_restart() -> io::Result<()> {
    for fault in [Boundary::Moving, Boundary::Moved, Boundary::Recording] {
        let mut pair = ready()?;
        let stopped = run(&mut pair, |at| {
            if at == fault {
                return Err(io::Error::other("lost"));
            }
            Ok(())
        });
        assert_eq!(stopped.unwrap_err().to_string(), "lost");
        let old = pair.local.join("old");
        let new = pair.local.join("new");
        assert_eq!(old.try_exists()?, fault == Boundary::Moving);
        assert_eq!(new.try_exists()?, fault != Boundary::Moving);
        let db = rusqlite::Connection::open(pair.local.with_file_name("profile/runtime.sqlite"))
            .unwrap();
        let version: u32 = db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 9, "schema 8 readers must refuse this profile");
        drop(db);
        blocked(&mut pair)?;
        pair = pair.reopen()?;
        blocked(&mut pair)?;
        pair.catalog = listing(&[(2, "new", b"one")])?;
        let result = run(&mut pair, |at| {
            assert_ne!(at, Boundary::Moving, "replayed a reserved move");
            Ok(())
        });
        if fault == Boundary::Moving {
            assert!(result.is_err());
            assert!(pair.profile.unresolved_move(7, "films"));
        } else {
            result?;
            assert!(!pair.profile.unresolved_move(7, "films"));
            assert_eq!(fs::read(new)?, b"one");
        }
    }
    Ok(())
}

#[test]
fn only_the_reserving_owner_can_cancel_before_submission() -> io::Result<()> {
    for name in ["old", "new"] {
        let mut pair = ready()?;
        let changed = pair.local.join(name);
        let mut entered = false;
        run(&mut pair, |at| {
            if at == Boundary::Moving {
                entered = true;
                fs::write(&changed, b"mine")?;
            }
            assert_ne!(at, Boundary::Moved);
            Ok(())
        })?;
        assert!(entered);
        assert_eq!(fs::read(changed)?, b"mine");
        assert!(pair.local.join("old").exists());
        assert_eq!(pair.local.join("new").exists(), name == "new");
        assert!(!pair.reopen()?.profile.unresolved_move(7, "films"));
    }
    Ok(())
}

#[test]
fn only_a_complete_reply_for_this_attempt_survives_an_interrupted_ack_commit() -> io::Result<()> {
    for damage in [
        None,
        Some("partial"),
        Some("00000000000000000000000000000000"),
    ] {
        let mut pair = ready()?;
        let result = run(&mut pair, |at| {
            if at == Boundary::MoveReply {
                return Err(io::Error::other("lost commit"));
            }
            Ok(())
        });
        assert_eq!(result.unwrap_err().to_string(), "lost commit");
        let claim = pair.profile.journal.reserved_move(7, "films").unwrap();
        let path = pair
            .profile
            .root
            .join(format!("move-{}.reply", claim.attempt));
        assert_eq!(fs::read_to_string(&path)?, claim.attempt);
        if let Some(text) = damage {
            fs::write(&path, text)?;
        }
        pair = pair.reopen()?;
        let outcome = run(&mut pair, |at| {
            assert_ne!(at, Boundary::Moving);
            Ok(())
        });
        if damage.is_some() {
            assert!(outcome.is_err());
            blocked(&mut pair)?;
        } else {
            outcome?;
            assert!(!path.exists());
            assert!(!pair.profile.has_unresolved_moves());
        }
        assert_eq!(fs::read(pair.local.join("new"))?, b"one");
    }
    Ok(())
}

#[test]
fn stop_start_discards_verification_already_waiting_for_the_owner() -> io::Result<()> {
    use std::task::{Context, Waker};
    let mut pair = ready()?;
    let result = run(&mut pair, |at| {
        if at == Boundary::Moved {
            return Err(io::Error::other("before verification"));
        }
        Ok(())
    });
    assert_eq!(result.unwrap_err().to_string(), "before verification");
    let status = pair.profile.move_status(7, "films").unwrap();
    assert_eq!(status.state, crate::profile::MoveState::Verifying);
    pair.profile.verify_move(7, "films")?;
    let wake = pair.profile.move_wake().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while wake
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending()
    {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    pair.profile.stop(true)?;
    fs::write(pair.local.join("new"), b"mine")?;
    pair.profile.stop(false)?;
    pair.profile.settle_move(Some(7)).unwrap().2?;
    assert!(pair.profile.has_unresolved_moves());
    let mut pair = pair.reopen()?;
    assert!(run(&mut pair, |_| panic!("unexpected publication")).is_err());
    assert_eq!(fs::read(pair.local.join("new"))?, b"mine");
    blocked(&mut pair)
}

#[test]
fn a_successful_reply_does_not_release_an_edit_or_an_occupied_source() -> io::Result<()> {
    for name in ["old", "new"] {
        let mut pair = ready()?;
        let changed = pair.local.join(name);
        let result = run(&mut pair, |at| {
            if at == Boundary::Moved {
                fs::write(&changed, b"two")?;
            }
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&changed)?, b"two");
        assert!(pair.local.join("new").try_exists()?);
        pair = pair.reopen()?;
        assert!(run(&mut pair, |_| Ok(())).is_err());
        blocked(&mut pair)?;
    }
    Ok(())
}

#[test]
fn an_alias_of_the_parent_cannot_take_either_name() -> io::Result<()> {
    let mut pair = ready()?;
    let result = run(&mut pair, |at| match at {
        Boundary::Moving => Err(io::Error::other("lost")),
        _ => Ok(()),
    });
    assert_eq!(result.unwrap_err().to_string(), "lost");
    let pair = pair.reopen()?;
    let op = pair.profile.latest(7)?.unwrap();
    let mut alias = op.directory.clone();
    alias.account = 8;
    alias.pair = "other".into();
    let parent = fs::File::open(&pair.local)?;
    let folder = crate::folders::Subfolder {
        root: 42,
        root_identity: crate::folders::directory_key(&fs::File::open(
            pair.local.parent().unwrap(),
        )?)?,
        path: "alias".into(),
    };
    let journal = &pair.profile.journal;
    assert!(journal.check_move(&alias, &folder.key(&parent)?).is_err());
    let unrelated = pair.local.join("other");
    fs::create_dir(&unrelated)?;
    journal.check_move(&alias, &folder.key(&fs::File::open(unrelated)?)?)
}

#[test]
fn a_failed_reservation_prevents_submission_and_a_failed_ack_prevents_replay() -> io::Result<()> {
    for action in ["INSERT", "UPDATE"] {
        let mut pair = ready()?;
        run(&mut pair, |_| Ok(()))?;
        let db = rusqlite::Connection::open(pair.local.with_file_name("profile/runtime.sqlite"))
            .unwrap();
        db.execute_batch(&format!(
            "CREATE TRIGGER fail BEFORE {action} ON scheduled_moves
             BEGIN SELECT RAISE(ABORT, 'move fault'); END;"
        ))
        .unwrap();
        pair.catalog = listing(&[(2, "old", b"one")])?;
        let mut submitted = false;
        let error = run(&mut pair, |at| {
            submitted |= at == Boundary::Moving;
            Ok(())
        })
        .unwrap_err();
        assert!(error.to_string().contains("move fault"), "{error}");
        assert_eq!(submitted, action == "UPDATE");
        assert_eq!(pair.local.join("old").exists(), submitted);
        db.execute_batch("DROP TRIGGER fail").unwrap();
        drop(db);
        pair = pair.reopen()?;
        assert_eq!(pair.profile.unresolved_move(7, "films"), submitted);
        if submitted {
            assert!(run(&mut pair, |_| panic!("replay")).is_err());
        }
    }
    Ok(())
}
