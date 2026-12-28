//! The private folder on another drive, after its folder pair was removed.

use super::stages::State;
use super::*;
use crate::folders::{Forbidden, forbidden};
use crate::profile::SavePhase;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

impl Pair {
    fn remove(&mut self, crash: Option<SavePhase>) -> io::Result<()> {
        let token = self.profile.remove(None, "films")?.0.token.clone();
        self.change(|pair| {
            pair.profile
                .apply_removal(&token, |phase| match crash == Some(phase) {
                    true => Err(io::Error::other("crash")),
                    false => Ok(()),
                })
        })
    }

    /// What the daemon does after a start or a settings change.
    fn tidy(&mut self) -> io::Result<()> {
        self.profile.drop_orphans(7)?;
        self.clean()
    }

    /// Add the pair again and publish the file from the other drive.
    fn returns(&mut self) -> io::Result<()> {
        let films = self.films();
        self.configure(&films)?;
        self.tidy()?;
        let next = self.survey()?;
        let request = match &next[..] {
            [Next::Resume(request)] => request.clone(),
            [Next::Download(2)] => {
                OTHER_DEVICE.set(true);
                let request = self.request(2);
                OTHER_DEVICE.set(false);
                request?
            }
            other => panic!("{other:?}"),
        };
        let now = SystemTime::now();
        let read = || Source::new(self.catalog.clone(), Default::default());
        let started = self
            .profile
            .start_fetch(7, &request, now, read, |_| Ok(()))?;
        if let Started::Fetch(fetch) = started {
            let write = |_: &Operation, offset: u64, stage: &mut Stage<'_>| {
                stage.write_all(&b"new bytes"[offset as usize..])
            };
            let fetched = fetch.run(|| false, write);
            self.profile.finish_fetch(fetched, now, |_| Ok(()))?;
        }
        self.commit(&request)?;
        assert_eq!(fs::read(self.local.join("a"))?, b"new bytes");
        Ok(())
    }
}

const STATES: [State; 3] = [State::Allocated, State::Staged, State::Verified];

#[test]
fn a_removed_pair_leaves_no_private_folder_and_can_come_back() -> io::Result<()> {
    for state in STATES {
        for restart in [false, true] {
            let (mut pair, _, stage) = Pair::stopped(state, true)?;
            let private = stage.parent().unwrap();
            pair.remove(None)?;
            assert!(stage.exists());
            if restart {
                pair = pair.reopen()?;
            }
            pair.tidy()?;
            assert!(!private.exists(), "{state:?} {restart}");
            assert_eq!(pair.profile.left, []);
            pair.reopen()?.returns()?;
        }
    }
    Ok(())
}

#[test]
fn a_removal_without_its_drive_keeps_what_a_later_add_needs() -> io::Result<()> {
    for state in STATES {
        for cleaned in [false, true] {
            let (mut pair, _, stage) = Pair::stopped(state, true)?;
            let away = pair.local.with_file_name("away");
            fs::rename(&pair.local, &away)?;
            pair.remove(None)?;
            pair.tidy()?;
            let mut pair = pair.reopen()?;
            pair.tidy()?;
            assert_eq!(pair.profile.left.len(), 1);
            fs::rename(&away, &pair.local)?;
            assert!(stage.exists(), "{state:?}");
            if cleaned {
                pair.tidy()?;
                assert!(!stage.parent().unwrap().exists());
            }
            pair.returns()?;
            let mut pair = pair.reopen()?;
            pair.tidy()?;
            assert_eq!(pair.profile.left, [], "{state:?} {cleaned}");
            assert!(!stage.exists());
        }
    }
    Ok(())
}

#[test]
fn a_private_folder_that_is_not_ours_is_never_deleted() -> io::Result<()> {
    for case in ["ours", "other folder", "other marker", "own file"] {
        let (mut pair, _, stage) = Pair::stopped(State::Allocated, true)?;
        let private = stage.parent().unwrap();
        let mine = private.join("mine");
        fs::write(&mine, "mine")?;
        pair.remove(None)?;
        pair.tidy()?;
        // No request is left, so only the check of the folder itself protects it.
        assert!(!stage.exists() && pair.profile.journal.unfinished()?.is_empty());
        match case {
            "ours" => fs::remove_file(&mine)?,
            "other folder" => {
                fs::rename(private, pair.local.join("moved"))?;
                fs::create_dir(private)?;
                fs::set_permissions(private, fs::Permissions::from_mode(0o700))?;
            }
            "other marker" => {
                fs::remove_file(&mine)?;
                let marker = private.join(".putio-sync-root");
                fs::write(marker, "0123456789abcdef0123456789abcdef")?;
            }
            _ => (),
        }
        for _ in 0..2 {
            pair.tidy()?;
            assert_eq!(private.exists(), case != "ours", "{case}");
            pair = pair.reopen()?;
        }
        if case == "own file" {
            pair.returns()?;
            assert_eq!(fs::read(&mine)?, b"mine");
        }
    }
    Ok(())
}

#[test]
fn a_crash_at_any_point_of_a_removal_can_be_continued() -> io::Result<()> {
    use SavePhase::{Checked, Exchanged, Staged};
    for crash in [Staged, Checked, Exchanged] {
        let (mut pair, request, stage) = Pair::stopped(State::Allocated, true)?;
        assert!(pair.remove(Some(crash)).is_err());
        let mut pair = pair.reopen()?;
        pair.tidy()?;
        let removed = pair.profile.download_pairs(7)?.is_empty();
        assert_eq!(removed, crash == Exchanged);
        assert_eq!(stage.exists(), !removed, "{crash:?}");
        assert_eq!(pair.profile.left, []);
        if !removed {
            assert_eq!(pair.survey()?, [Next::Resume(request)]);
        }
        pair.returns()?;
    }
    // The folder lost its marker, but the daemon ended before it deleted the folder.
    for add in [false, true] {
        let (mut pair, _, stage) = Pair::stopped(State::Allocated, true)?;
        let private = stage.parent().unwrap();
        fs::write(private.join("mine"), "mine")?;
        pair.remove(None)?;
        pair.tidy()?;
        assert_eq!(pair.profile.left.len(), 1);
        fs::remove_file(private.join("mine"))?;
        fs::remove_file(private.join(".putio-sync-root"))?;
        let mut pair = pair.reopen()?;
        if !add {
            pair.tidy()?;
            assert!(!private.exists());
        }
        pair.returns()?;
    }
    Ok(())
}

fn copy(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir(to)?;
    fs::set_permissions(to, from.metadata()?.permissions())?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let to = to.join(entry.file_name());
        if entry.metadata()?.is_dir() {
            copy(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

#[test]
fn a_copy_with_a_private_folder_is_refused_until_the_user_moves_it() -> io::Result<()> {
    let (mut pair, _, stage) = Pair::stopped(State::Allocated, true)?;
    let private = stage.parent().unwrap().file_name().unwrap().to_owned();
    let other = pair.local.with_file_name("copy");
    copy(&pair.local, &other)?;
    pair.remove(None)?;
    let local = pair.local.clone();
    let mut add = |local: &Path, apart| {
        OTHER_DEVICE.set(apart);
        let added = pair.profile.add(&pair.catalog, 0, local);
        OTHER_DEVICE.set(false);
        added
    };
    assert!(add(&local, true).is_ok(), "our own private folder");
    assert!(add(&other, false).is_ok(), "no private folder is needed");
    let error = add(&other, true).err().expect("a refusal");
    let expected = Forbidden::Copied(private.clone().into());
    assert_eq!(forbidden(&error), Some(&expected));
    assert!(
        other
            .join(&private)
            .join(stage.file_name().unwrap())
            .exists()
    );
    fs::rename(other.join(&private), other.with_file_name("moved"))?;
    assert!(add(&other, true).is_ok());
    pair.tidy()?;
    pair.local = other;
    pair.returns()
}

#[test]
fn no_check_takes_a_waiting_folder_for_another_one() -> io::Result<()> {
    let (mut pair, _, stage) = Pair::stopped(State::Allocated, true)?;
    fs::write(stage.parent().unwrap().join("mine"), "mine")?;
    pair.remove(None)?;
    pair.tidy()?;
    let (local, profile) = (pair.local.clone(), pair.private(""));
    let other = local.with_file_name("other");
    fs::create_dir(&other)?;
    let (root, _) = crate::folders::Root::inspect(&other, &profile, None)?;
    let held = hold(&local)?;
    let errors = [
        crate::folders::known(&local, &profile).err(),
        root.overlaps_location(&other, &local).err(),
        crate::folders::nearest(&local.join("new")).err(),
        pair.profile.left[0].fits(7, &local, &profile).err(),
    ];
    for (check, error) in errors.into_iter().enumerate() {
        let error = error.unwrap_or_else(|| panic!("check {check} gave an answer"));
        assert!(
            crate::folders::is_waiting(&error) && !super::super::folder_changed(&error),
            "{check}: {error}"
        );
    }
    fs::remove_file(held)
}

/// The file 2 in the folder of the pair `films`, next to an empty one of the pair `other`.
fn two_folders(bytes: &[u8]) -> io::Result<Catalog> {
    let entry = |id, parent, name: &str, version: Option<Version>| Entry {
        id: FileId::new(id),
        parent: FileId::new(parent),
        name: name.into(),
        directory: version.is_none(),
        version,
    };
    let file = entry(2, 1, "a", Some(Version::of(bytes)));
    let entries = [entry(1, 0, "Films", None), entry(9, 0, "Other", None), file];
    Catalog::new(7, entries)?.with_complete_trees(&[FileId::new(1), FileId::new(9)])
}

fn two_pairs() -> io::Result<(Pair, std::path::PathBuf)> {
    let mut pair = Pair::new(&[])?;
    pair.catalog = two_folders(b"old")?;
    pair.configure("")?;
    let other = pair.local.with_file_name("other");
    fs::create_dir(&other)?;
    let films = pair.films().replace("remote = 0", "remote = 1");
    let table = films.replace("films]", "other]").replace("= 1", "= 9");
    let table = table.replace(pair.local.to_str().unwrap(), other.to_str().unwrap());
    pair.configure(&format!("{films}{table}"))?;
    Ok((pair, other))
}

#[test]
fn a_pair_leaves_while_the_folder_of_another_one_waits() -> io::Result<()> {
    let (mut pair, other) = two_pairs()?;
    pair.stop_at(State::Allocated, true)?;
    let held = hold(&other)?;
    pair.remove(None)?;
    assert_eq!(pair.profile.left.len(), 1);
    fs::remove_file(held)?;

    // The user's own file of the waiting pair stays, and returns later.
    let (mut pair, _) = two_pairs()?;
    let request = pair.request(2)?;
    pair.complete(&request, b"old")?;
    pair.catalog = two_folders(b"new")?;
    let mut pair = pair.reopen()?;
    pair.survey()?;
    let request = pair.request(2)?;
    let mut pair = pair.interrupt(&request, Boundary::Installed)?;
    let backup = pair.private(&format!("{request}.previous"));
    fs::write(&backup, b"mine")?;
    let held = hold(&pair.local)?;
    let token = pair.profile.remove(None, "other")?.0.token.clone();
    pair.profile.apply_removal(&token, |_| Ok(()))?;
    assert_eq!(fs::read(&backup)?, b"mine");
    fs::remove_file(held)?;
    while let Err(error) = pair.remove(None) {
        assert!(crate::folders::is_waiting(&error), "{error}");
    }
    assert_eq!(fs::read(pair.local.join("a"))?, b"mine");
    Ok(())
}

#[test]
fn a_private_folder_stays_while_a_request_can_still_use_it() -> io::Result<()> {
    let mut pair = Pair::new(&[(2, "a", b"new bytes")])?;
    let request = pair.request_in(true)?;
    let op = pair.profile.operation(7, &request)?;
    let private = pair.local.join(op.staging.unwrap().name());
    pair.remove(None)?;
    pair.clean()?;
    assert!(private.exists());
    pair.tidy()?;
    assert!(!private.exists());
    assert!(pair.profile.journal.unfinished()?.is_empty());
    assert_eq!(pair.profile.left, []);
    Ok(())
}
