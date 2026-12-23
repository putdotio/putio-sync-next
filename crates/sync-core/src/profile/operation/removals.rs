use super::super::journal::scope;
use super::{
    Boundary, Change, Directory, Download, Goal, Operation, Outcome, Profile, Rescan, Source,
    Stage, Stream, stale,
};
use crate::folders::{Bindings, Catalog, Mode, PlanItem, Settings, destination_parent, nonce};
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
        let dir = destination_parent(&dir, &folder.path)?;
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
            || catalog.version(id) != Some(file.content.version)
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

    pub fn check_download_destination(&self, account: u64, request: &str) -> io::Result<()> {
        let op = self.operation(account, request)?;
        let settings = Self::checked_settings(&self.root, &self.active, account)?;
        op.destination(&self.root, &self.bindings, &settings)?;
        Ok(())
    }

    /// Scheduling hint only. Always revalidate the prefix and content before publication.
    pub fn stream_needs_media(&self, account: u64, request: &str) -> io::Result<bool> {
        let op = self.operation(account, request)?;
        let Outcome::Allocated(identity) = op.outcome else {
            return Ok(op.outcome == Outcome::Intent);
        };
        if op.content.size == 0 {
            return Ok(true);
        }
        let entry = statat(self.scratch(&op)?, op.stage(), AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(
            rustix::fs::FileType::from_raw_mode(entry.st_mode) != rustix::fs::FileType::RegularFile
                || entry.st_ino != identity
                || u64::try_from(entry.st_size) != Ok(op.content.size),
        )
    }

    /// Identify the sole other pending download if this request still blocks its pair.
    /// Recheck eligibility through interrupted_streams after cancellation or rollback.
    pub fn waiting_download(&self, account: u64, request: &str) -> io::Result<Option<String>> {
        let key = self.operation(account, request)?.pair_key()?;
        let mut pending = self.journal.pending_in(&key);
        match (pending.next(), pending.next(), pending.next()) {
            (Some(first), Some(second), None) if first == request => Ok(Some(second.clone())),
            (Some(first), Some(second), None) if second == request => Ok(Some(first.clone())),
            _ => Ok(None),
        }
    }

    /// Return interrupted automatic streams with a saved allocation for this account and settings revision.
    /// Revalidate through stage_with, then advance through verification and commit.
    pub fn interrupted_streams(&self, account: u64) -> io::Result<Vec<String>> {
        let mut requests = Vec::new();
        if self.runtime()?.1 {
            return Ok(requests);
        }
        for request in self.journal.pending_requests() {
            let op = self.journal.get(request)?.ok_or_else(stale)?;
            if op.directory.account == account
                && op.revision == self.revision
                && op.streamed
                && op.resumable_download()
                && op.outcome != Outcome::Intent
                && !self.running.contains(request)
                && self.journal.can_resume(&op.pair_key()?, request)
            {
                requests.push(op.id);
            }
        }
        Ok(requests)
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
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Option<Operation>> {
        self.rescan(
            Rescan {
                account,
                revision,
                pair,
                now,
            },
            read,
            None,
            observe,
        )
    }

    /// Stream eligible downloads from a verified synthetic catalog. The writer
    /// must verify the existing prefix before requesting a suffix. The reader
    /// must be local because it also runs inside the journal transaction.
    pub fn rescan_with(
        &mut self,
        request: Rescan<'_>,
        read: impl Fn() -> io::Result<Source>,
        mut write: impl FnMut(&Operation, u64, &mut Stage<'_>) -> io::Result<()>,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Option<Operation>> {
        self.rescan(request, read, Some(&mut write), observe)
    }

    fn rescan(
        &mut self,
        Rescan {
            account,
            revision,
            pair,
            now,
        }: Rescan<'_>,
        read: impl Fn() -> io::Result<Source>,
        mut write: Option<&mut Stream<'_>>,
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
            let op = self.journal.download(&key, id)?;
            let request = match op {
                Some(op) if self.running.contains(&op.id) => continue,
                Some(op) if op.resumable_download() && self.journal.can_resume(&key, &op.id) => {
                    op.id
                }
                _ if self.journal.pending_in(&key).next().is_some() => continue,
                Some(op)
                    if item.action == Action::ReviewMissing(Side::Local)
                        && let Outcome::Committed(file) | Outcome::Recovered(file) = op.outcome
                        && !scan.observed.contains(&file.identity) =>
                {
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
                previous if item.action == Action::Download => {
                    let Some(version) = source.catalog.version(id) else {
                        continue;
                    };
                    let allowed = || {
                        self.journal
                            .can_download(&key, id, version, &source.catalog)
                    };
                    let eligible = match previous {
                        None => allowed(),
                        Some(op) => match op.outcome {
                            Outcome::Removed(file) => version != file.content.version,
                            Outcome::Committed(file) | Outcome::Recovered(file) => {
                                version != file.content.version
                                    && item.path == op.local_path()
                                    && scan.observed.contains(&file.identity)
                                    && source.catalog.matches_file(
                                        id,
                                        op.directory.parent,
                                        &op.mapping.remote,
                                    )
                                    && allowed()
                            }
                            _ => false,
                        },
                    };
                    if !eligible {
                        continue;
                    }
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
                _ => continue,
            };
            if let Some(write) = write.as_deref_mut() {
                self.stage_with(account, &request, now, &read, write, &mut observe)?;
            } else {
                self.advance(account, &request, Goal::Stage, now, &read, &mut observe)?;
            }
            self.advance(account, &request, Goal::Verify, now, &read, &mut observe)?;
            last = Some(self.advance(account, &request, Goal::Commit, now, &read, &mut observe)?);
        }
        Ok(last)
    }
}
