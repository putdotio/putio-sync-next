use super::super::journal::scope;
use super::{
    Boundary, Change, Directory, Download, Goal, Operation, Outcome, Profile, Source, stale,
};
use crate::folders::{Bindings, Catalog, Mode, PlanItem, Settings, descendant, nonce};
use crate::planner::{Action, Receipt, Side};
use rustix::fs::{AtFlags, statat};
use std::fs::File;
use std::io;
use std::path::Path;
use std::time::SystemTime;

impl Operation {
    fn root(&self) -> (Directory, &[u8]) {
        let mut directory = self.directory.clone();
        let identity = match &self.subfolder {
            Some(folder) => {
                directory.parent = folder.root;
                &folder.root_identity
            }
            None => &self.identity,
        };
        (directory, identity)
    }

    pub(in crate::profile) fn pair_key(&self) -> io::Result<Vec<u8>> {
        let (directory, identity) = self.root();
        scope(&directory, identity)
    }

    pub(super) fn destination(
        &self,
        profile: &Path,
        bindings: &Bindings,
        settings: &Settings,
    ) -> io::Result<File> {
        let (root, identity) = self.root();
        let dir = bindings.recovery_root(profile, settings, &root, identity)?;
        let Some(folder) = &self.subfolder else {
            return Ok(dir);
        };
        let dir = descendant(&dir, &folder.path)?;
        if folder.key(&dir)? != self.identity {
            return Err(stale());
        }
        Ok(dir)
    }
}

impl Profile {
    fn confirm_removal(
        &mut self,
        mut op: Operation,
        file: Receipt,
        item: &PlanItem,
        catalog: &Catalog,
        read: &impl Fn() -> io::Result<Source>,
        observe: &mut impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Operation> {
        observe(Boundary::ConfirmingRemoval)?;
        let id = op.mapping.id;
        let poll = self.poll_file(catalog, &op.directory.pair, Some(id))?;
        if op.directory != poll.baseline.directory
            || op.identity != poll.identity
            || op.subfolder != poll.subfolder
            || poll.observed.contains(&file.identity)
            || !poll.items.contains(item)
            || catalog.verified(id) != Some(file.content)
        {
            return Err(stale());
        }
        op.id = nonce()?;
        op.revision = self.revision;
        op.baseline = poll.baseline.revision;
        op.change = Change::Remove;
        op.streamed = false;
        op.outcome = Outcome::Removed(file);
        op.remote = poll.remote;
        op.local = super::generation(&poll.local, &op.mapping.local, &op.change)?;
        self.journal.finish(&op, Some(poll.baseline), |phase| {
            observe(phase)?;
            if read()?.catalog != *catalog {
                return Err(stale());
            }
            let settings = Self::checked_settings(&self.root, &self.active, op.directory.account)?;
            let dir = op.destination(&self.root, &self.bindings, &settings)?;
            match statat(&dir, &op.mapping.local, AtFlags::SYMLINK_NOFOLLOW) {
                Err(rustix::io::Errno::NOENT) => Ok(()),
                Err(error) => Err(error.into()),
                Ok(_) => Err(stale()),
            }
        })?;
        observe(Boundary::Removed)?;
        Ok(op)
    }

    /// Rescan one download-only pair against a bounded synthetic replica.
    /// The reader must use only the replica; it runs again inside the journal transaction.
    /// Returns the last operation recorded by this scan, if any.
    pub fn rescan_local(
        &mut self,
        account: u64,
        revision: u64,
        pair: &str,
        now: SystemTime,
        read: impl Fn() -> io::Result<Source>,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Option<Operation>> {
        self.running()?;
        if revision != self.revision {
            return Err(stale());
        }
        let source = read()?;
        if source.catalog.account() != account {
            return Err(stale());
        }
        let scan = self.poll(&source.catalog, pair)?;
        if scan.mode != Mode::Download {
            return Err(io::Error::other("Choose a download-only folder pair."));
        }
        let key = scope(&scan.baseline.directory, &scan.identity)?;
        let mut last = None;
        for item in &scan.items {
            let Some(id) = item.remote else {
                continue;
            };
            let Some(op) = self.journal.download(&key, id)? else {
                continue;
            };
            let request = match (op.outcome, item.action) {
                (
                    Outcome::Committed(file) | Outcome::Recovered(file),
                    Action::ReviewMissing(Side::Local),
                ) if !scan.observed.contains(&file.identity) => {
                    last = Some(self.confirm_removal(
                        op,
                        file,
                        item,
                        &source.catalog,
                        &read,
                        &mut observe,
                    )?);
                    continue;
                }
                (Outcome::Removed(file), Action::Download)
                    if source
                        .catalog
                        .verified(id)
                        .is_some_and(|version| version != file.content) =>
                {
                    if item
                        .path
                        .parent()
                        .is_some_and(|parent| scan.missing_parents.contains(parent))
                    {
                        continue;
                    }
                    let request = nonce()?;
                    self.prepare(&source, pair, id, &request, Download::Rescan, &mut observe)?;
                    request
                }
                _ if op.resumable_download() => op.id,
                _ => continue,
            };
            for goal in [Goal::Stage, Goal::Verify, Goal::Commit] {
                last = Some(self.advance(account, &request, goal, now, &read, &mut observe)?);
            }
        }
        Ok(last)
    }
}
