//! The private folder on another drive, after its folder pair was removed.

use super::stages::State;
use super::*;
use crate::profile::SavePhase;
use std::fs;
use std::os::unix::fs::PermissionsExt;

impl Pair {
    fn remove(&mut self, crash: Option<SavePhase>) -> io::Result<()> {
        let token = self.profile.remove(None, "films")?.0.token.clone();
        self.profile
            .apply_removal(&token, |phase| match crash == Some(phase) {
                true => Err(io::Error::other("crash")),
                false => Ok(()),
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
