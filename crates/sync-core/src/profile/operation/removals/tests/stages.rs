use super::super::super::stage::volume::OTHER_DEVICE;
use super::*;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

const NEW: &[u8] = b"new bytes";

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Allocated,
    Staged,
    Verified,
}

const STATES: [State; 3] = [State::Allocated, State::Staged, State::Verified];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Damage {
    Deleted,
    Replaced,
    Extended,
    Edited,
}

impl Damage {
    fn apply(self, stage: &Path) -> io::Result<()> {
        match self {
            Self::Deleted => fs::remove_file(stage),
            Self::Replaced => {
                let other = stage.with_extension("other");
                fs::write(&other, fs::read(stage)?)?;
                fs::rename(other, stage)
            }
            Self::Extended => fs::write(stage, b"new bytes and more"),
            Self::Edited => {
                let bytes = vec![b'x'; fs::read(stage)?.len()];
                fs::write(stage, bytes)
            }
        }
    }
}

impl Pair {
    /// One automatic download that stopped in this state, staged next to the profile or in the
    /// private folder of another volume.
    fn stopped(state: State, apart: bool) -> io::Result<(Self, String, PathBuf)> {
        let mut pair = Self::new(&[(2, "a", NEW)])?;
        let (request, stage) = pair.stop_at(state, apart)?;
        Ok((pair, request, stage))
    }

    fn stop_at(&mut self, state: State, apart: bool) -> io::Result<(String, PathBuf)> {
        OTHER_DEVICE.set(apart);
        let request = self.request(2);
        OTHER_DEVICE.set(false);
        let request = request?;
        let read = || Source::new(self.catalog.clone(), Default::default());
        let now = SystemTime::now();
        let started = self
            .profile
            .start_fetch(7, &request, now, read, |_| Ok(()))?;
        let Started::Fetch(fetch) = started else {
            panic!("nothing to fetch");
        };
        let partial = state == State::Allocated;
        let fetched = fetch.run(
            || false,
            |_, _, stage| {
                stage.write_all(if partial { &NEW[..3] } else { NEW })?;
                match partial {
                    true => Err(io::ErrorKind::Interrupted.into()),
                    false => Ok(()),
                }
            },
        );
        let finished = self.profile.finish_fetch(fetched, now, |_| Ok(()));
        assert_eq!(finished.is_err(), partial);
        if state == State::Verified {
            let profile = &mut self.profile;
            profile.advance(7, &request, Goal::Verify, now, read, |_| Ok(()))?;
        }
        let op = self.profile.operation(7, &request)?;
        assert_eq!(op.staging.is_some(), apart);
        let folder = match &op.staging {
            Some(staging) => self.local.join(staging.name()),
            None => self.local.with_file_name("profile"),
        };
        Ok((request, folder.join(op.stage())))
    }

    fn attempt(&mut self, next: Next, now: SystemTime) -> io::Result<()> {
        let request = match next {
            Next::Download(id) => self.request(id)?,
            Next::Resume(request) => request,
        };
        let read = || Source::new(self.catalog.clone(), Default::default());
        let profile = &mut self.profile;
        if let Started::Fetch(fetch) = profile.start_fetch(7, &request, now, read, |_| Ok(()))? {
            let write = |_: &Operation, offset: u64, stage: &mut Stage<'_>| {
                stage.write_all(&NEW[usize::try_from(offset).expect("an offset")..])
            };
            let fetched = fetch.run(|| false, write);
            profile.finish_fetch(fetched, now, |_| Ok(()))?;
        }
        for goal in [Goal::Verify, Goal::Commit] {
            profile.advance(7, &request, goal, now, read, |_| Ok(()))?;
        }
        Ok(())
    }

    /// Work like the daemon until nothing is left. Return the errors on the way.
    fn settle(&mut self) -> io::Result<Vec<String>> {
        let mut errors = Vec::new();
        let mut now = SystemTime::now();
        for _ in 0..6 {
            let before = crate::folders::READS.get();
            let next = self.survey()?.pop();
            assert_eq!(crate::folders::READS.get(), before);
            let Some(next) = next else {
                break;
            };
            now += Duration::from_secs(3600);
            errors.extend(self.attempt(next, now).err().map(|error| error.to_string()));
        }
        Ok(errors)
    }

    fn assert_complete(&mut self, case: &str) -> io::Result<()> {
        assert_eq!(self.survey()?, [], "{case}");
        assert_eq!(self.profile.journal.pending_requests().count(), 0, "{case}");
        assert_eq!(fs::read(self.local.join("a"))?, NEW, "{case}");
        let files = fs::read_dir(&self.local)?.map(|entry| Ok(entry?.file_name()));
        let files: Vec<_> = files.collect::<io::Result<_>>()?;
        let visible = |name: &&std::ffi::OsString| !name.to_string_lossy().starts_with('.');
        assert_eq!(files.iter().filter(visible).count(), 1, "{case}: {files:?}");
        Ok(())
    }
}

#[test]
fn a_missing_or_damaged_stage_starts_a_new_download() -> io::Result<()> {
    use Damage::{Deleted, Edited, Extended, Replaced};
    for state in STATES {
        for damage in [Deleted, Replaced, Extended, Edited] {
            for (apart, restart) in [(false, false), (false, true), (true, true)] {
                let case = format!("{state:?} {damage:?} apart: {apart} restart: {restart}");
                let (mut pair, request, stage) = Pair::stopped(state, apart)?;
                damage.apply(&stage)?;
                let left = fs::read(&stage).ok();
                if restart {
                    pair = pair.reopen()?;
                }
                let errors = pair.settle()?;
                assert!(errors.len() < 2, "{case}: {errors:?}");
                assert!(
                    !errors.iter().any(|error| error.contains("operation")),
                    "{case}: {errors:?}"
                );
                pair.assert_complete(&case)?;
                if (state, damage) == (State::Allocated, Edited) {
                    continue;
                }
                let outcome = pair.profile.operation(7, &request)?.outcome;
                assert_eq!(outcome, Outcome::Dropped, "{case}");
                assert_eq!(fs::read(&stage).ok(), left, "{case}");
            }
        }
    }
    Ok(())
}

#[test]
fn a_deleted_private_folder_starts_a_new_download() -> io::Result<()> {
    for state in STATES {
        let (pair, _, stage) = Pair::stopped(state, true)?;
        fs::remove_dir_all(stage.parent().expect("a private folder"))?;
        let mut pair = pair.reopen()?;
        assert_eq!(pair.settle()?, [""; 0]);
        pair.assert_complete(&format!("{state:?}"))?;
    }
    Ok(())
}

#[test]
fn a_drive_or_private_folder_out_of_reach_keeps_the_request() -> io::Result<()> {
    for state in STATES {
        let (mut pair, request, stage) = Pair::stopped(state, true)?;
        let folder = stage.parent().expect("a private folder").to_owned();
        let access = |mode| fs::set_permissions(&folder, PermissionsExt::from_mode(mode));
        let away = pair.local.with_file_name("away");
        let scan = pair.profile.poll(&pair.catalog, "films")?;
        let op = pair.profile.operation(7, &request)?;

        fs::rename(&pair.local, &away)?;
        assert!(pair.profile.fits(&op, &scan, &pair.catalog)?, "{state:?}");
        assert!(pair.survey().is_err());
        fs::create_dir(&pair.local)?;
        assert!(pair.profile.stage_fits(&op), "{state:?}");
        assert!(pair.survey().is_err());
        fs::remove_dir(&pair.local)?;
        fs::rename(&away, &pair.local)?;

        access(0o000)?;
        assert!(pair.profile.fits(&op, &scan, &pair.catalog)?, "{state:?}");
        assert!(pair.survey().is_err());
        access(0o700)?;

        assert_eq!(pair.profile.operation(7, &request)?, op);
        let inode = stage.metadata()?.ino();
        assert_eq!(pair.survey()?, [Next::Resume(request)]);
        assert_eq!(pair.settle()?, [""; 0]);
        pair.assert_complete(&format!("{state:?}"))?;
        assert_eq!(pair.local.join("a").metadata()?.ino(), inode);
    }
    Ok(())
}

#[test]
fn errors_of_automatic_downloads_never_advise_an_operation_command() -> io::Result<()> {
    let (mut pair, request, _) = Pair::stopped(State::Verified, false)?;
    let folder = pair.local.clone();
    let access = |mode| fs::set_permissions(&folder, PermissionsExt::from_mode(mode));
    let now = SystemTime::now();
    let read = || Source::new(pair.catalog.clone(), Default::default());
    access(0o500)?;
    let denied = pair
        .profile
        .advance(7, &request, Goal::Commit, now, read, |_| Ok(()));
    let compared = pair.survey();
    access(0o700)?;
    for error in [denied.map(drop), compared.map(drop)] {
        let error = error.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("Restore write access"));
        assert!(!error.to_string().contains("operation"), "{error}");
    }
    Ok(())
}
