use super::{
    Boundary, Change, File, MetadataExt, Operation, Outcome, Profile, Receipt, io, move_exclusive,
    receipt, stale,
};
use crate::folders::Filters;
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Undo {
    Retract,
    Restore,
    Rename,
    Finish,
}

impl Operation {
    pub(super) fn private_place(&self) -> String {
        self.staging.as_ref().map_or_else(
            || "the profile directory".to_owned(),
            |staging| format!("{} in the paired folder", staging.name()),
        )
    }

    fn undo(&self, scratch: &File, dir: &File, file: Receipt) -> io::Result<Undo> {
        let staged = if matches!(self.change, Change::Create | Change::Replace(_)) {
            let stage = self.stage();
            let inspect = |reason| {
                io::Error::other(format!(
                    "Inspect {stage} in {}: {reason}. Move it to a safe, unused name before retrying operation rollback. Keep {}.",
                    self.private_place(),
                    self.backup()
                ))
            };
            match receipt(scratch, &stage).map_err(|error| inspect(error.to_string()))? {
                Some(found) if found != file => return Err(inspect("unexpected file".into())),
                entry => entry,
            }
        } else {
            None
        };
        let target = receipt(dir, &self.mapping.local)?;
        let blocked = || {
            io::Error::other(format!(
                "Cannot prove ownership. Keep {:?}, {} and {}. Restore the original to its vacant name or move a new occupant aside, then repeat operation rollback.",
                self.mapping.local,
                self.backup(),
                self.stage()
            ))
        };
        match &self.change {
            Change::RemoteUpdate(_) | Change::Rebind { .. } | Change::Remove => Err(stale()),
            Change::Rename { from, receipt: old } => {
                let original = receipt(dir, from)?;
                if original.is_some_and(|found| found.identity == old.identity)
                    || target.is_none_or(|found| found.identity != old.identity)
                {
                    Ok(Undo::Finish)
                } else if original.is_none() && target == Some(*old) {
                    Ok(Undo::Rename)
                } else {
                    Err(blocked())
                }
            }
            Change::Create => match (staged, target) {
                (None, None) => Ok(Undo::Finish),
                (Some(_), _) => Ok(Undo::Finish),
                (None, Some(installed)) if installed == file => Ok(Undo::Retract),
                _ => Err(blocked()),
            },
            Change::Replace(old) => {
                let backup = receipt(scratch, &self.backup())?;
                if backup.is_none()
                    && (target.is_some_and(|found| found.identity == old.identity)
                        || staged.is_some())
                {
                    Ok(Undo::Finish)
                } else if backup != Some(*old) {
                    Err(blocked())
                } else if target.is_none() {
                    Ok(Undo::Restore)
                } else if target == Some(file) && staged.is_none() {
                    Ok(Undo::Retract)
                } else {
                    Err(blocked())
                }
            }
        }
    }
}

impl Profile {
    fn rollback_root(&self, op: &Operation, scratch: &File) -> io::Result<File> {
        self.running()?;
        let scope = &op.directory;
        let settings = Self::checked_settings(&self.root, &self.active, scope.account)?;
        let pair = settings.pairs.get(&scope.pair).ok_or_else(stale)?;
        let filters = Filters::new(&settings.exclude, &pair.exclude)?;
        let prefix = op
            .subfolder
            .as_ref()
            .map_or(Path::new(""), |s| s.path.as_path());
        if filters.excluded(&prefix.join(&op.mapping.local))
            || matches!(&op.change, Change::Rename { from, .. } if filters.excluded(&prefix.join(from)))
        {
            return Err(io::Error::other(
                "Review the folder exclusions before rollback.",
            ));
        }
        let dir = op.destination(&self.root, &self.bindings, &settings)?;
        self.check_scratch(op)?;
        if dir.metadata()?.dev() != scratch.metadata()?.dev() {
            return Err(stale());
        }
        op.check_baseline(&self.journal.baseline(scope.clone(), &op.identity)?)?;
        Ok(dir)
    }

    /// Reverse an interrupted local commit. Retain staged bytes for inspection.
    pub fn rollback(
        &mut self,
        account: u64,
        id: &str,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Operation> {
        let mut op = self.operation(account, id)?;
        if op.remote_update() {
            return Err(io::Error::other(
                "Inspect the remote update. Local rollback cannot undo it.",
            ));
        }
        let file = match op.outcome {
            Outcome::RolledBack => return Ok(op),
            Outcome::Ambiguous(file) | Outcome::RollingBack(file) => file,
            _ => {
                return Err(io::Error::other(
                    "Only interrupted local commits can roll back.",
                ));
            }
        };
        let scratch = self.scratch(&op)?;
        if matches!(op.outcome, Outcome::Ambiguous(_)) {
            op.undo(&scratch, &self.rollback_root(&op, &scratch)?, file)?;
            op.outcome = Outcome::RollingBack(file);
            op.retry = None;
            self.journal.save(&op, &mut observe)?;
            observe(Boundary::RollingBack)?;
        }
        let target = &op.mapping.local;
        let mut previous = None;
        loop {
            let dir = self.rollback_root(&op, &scratch)?;
            let action = op.undo(&scratch, &dir, file)?;
            let mut before = |boundary| {
                observe(boundary)?;
                self.check_scratch(&op)?;
                if op.undo(&scratch, &dir, file)? != action {
                    return Err(stale());
                }
                Ok(())
            };
            match (previous, action) {
                (_, Undo::Finish) => break,
                (None, Undo::Retract) => {
                    before(Boundary::BeforeRetract)?;
                    observe(Boundary::RetractChecked)?;
                    move_exclusive(&dir, target, &scratch, &op.stage())?;
                    observe(Boundary::Retracted)?;
                }
                (None | Some(Undo::Retract), Undo::Restore) => {
                    before(Boundary::BeforeRestore)?;
                    move_exclusive(&scratch, &op.backup(), &dir, target)?;
                    observe(Boundary::Restored)?;
                }
                (None, Undo::Rename) => {
                    let Change::Rename { from, .. } = &op.change else {
                        return Err(stale());
                    };
                    before(Boundary::BeforeRestore)?;
                    move_exclusive(&dir, target, &dir, from)?;
                    observe(Boundary::Restored)?;
                }
                _ => return Err(stale()),
            }
            previous = Some(action);
        }
        op.outcome = Outcome::RolledBack;
        self.journal.finish(&op, None, &mut observe)?;
        observe(Boundary::RolledBack)?;
        Ok(op)
    }
}
