//! A download between two visits to the profile. The profile starts and finishes it. In
//! between, any thread can fetch the bytes while the profile serves other work.

#[cfg(test)]
mod tests;

use super::stage::{Stage, failed_write};
use super::{
    Boundary, Change, Goal, Operation, Outcome, Profile, Retry, Source, StreamFailure, counts,
    stale, unattended,
};
use crate::folders::Reading;
use crate::planner::Version;
use crate::profile::Deadlines;
use rustix::fs::{Mode, OFlags, openat};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Weak};
use std::time::SystemTime;

/// A worker can write to its staged file until it ends, so it also keeps the profile locked.
type Lease = Arc<Deadlines>;

/// The lost files of a request, and its last failure.
type Attempts = (u8, Option<Retry>);

/// The downloads handed out and not returned yet. A dropped download returns by itself.
#[derive(Default)]
pub(in crate::profile) struct Running {
    leases: BTreeMap<String, Weak<Deadlines>>,
    /// What each worker found when it read the file that its download replaces.
    replaced: BTreeMap<String, Reading>,
    /// The attempts of dropped downloads. The next request for the same version continues them.
    dropped: BTreeMap<(Vec<u8>, u64), (Version, Attempts)>,
    /// Dropped requests whose staged file the next steps delete.
    pub(super) leftovers: BTreeSet<String>,
    /// Dropped requests whose staged file could not be deleted. The log names each one once.
    pub(super) reported: BTreeSet<String>,
}

impl Running {
    pub(super) fn requests(&self) -> impl Iterator<Item = &str> {
        let running = self.leases.iter();
        let running = running.filter(|(_, lease)| lease.strong_count() > 0);
        running.map(|(id, _)| id.as_str())
    }

    pub(super) fn contains(&self, id: &str) -> bool {
        let lease = self.leases.get(id);
        lease.is_some_and(|lease| lease.strong_count() > 0)
    }

    pub(super) fn check(&self, id: &str) -> io::Result<()> {
        if self.contains(id) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "This download is running. Wait until it stops.",
            ));
        }
        Ok(())
    }

    /// Take what the worker found in the file that this download replaces.
    pub(super) fn take_replaced(&mut self, id: &str) -> Option<Reading> {
        self.replaced.remove(id)
    }

    pub(super) fn attempts(&self, file: &(Vec<u8>, u64), version: Version) -> Attempts {
        let dropped = self.dropped.get(file);
        let same = dropped.filter(|(dropped, _)| *dropped == version);
        same.map(|(_, attempts)| *attempts).unwrap_or_default()
    }

    pub(super) fn keep_attempts(
        &mut self,
        file: (Vec<u8>, u64),
        version: Version,
        attempts: Attempts,
    ) {
        self.dropped.insert(file, (version, attempts));
    }

    pub(super) fn forget_attempts(&mut self, file: &(Vec<u8>, u64)) {
        self.dropped.remove(file);
    }

    pub(super) fn forget_all_attempts(&mut self) {
        self.dropped.clear();
    }

    pub(super) fn lease(&mut self, id: &str, profile: Deadlines) -> Lease {
        let lease = Arc::new(profile);
        self.leases.retain(|_, other| other.strong_count() > 0);
        self.leases.insert(id.to_owned(), Arc::downgrade(&lease));
        lease
    }
}

pub enum Started {
    Fetch(Fetch),
    /// Nothing is left to fetch.
    Settled(Operation),
}

/// One staged file that waits for its missing bytes.
#[must_use]
pub struct Fetch {
    op: Operation,
    offset: u64,
    stage: File,
    /// The staged file is complete, and only has to be read again after a restart.
    complete: bool,
    /// The local file that this download replaces.
    old: Option<File>,
    /// More files of an interrupted update.
    others: Vec<File>,
    lease: Lease,
}

/// Return this to `Profile::finish_fetch`.
#[must_use]
pub struct Fetched {
    op: Operation,
    /// New bytes arrived and stayed.
    grew: bool,
    result: io::Result<Option<Reading>>,
    old: Option<Reading>,
    others: Vec<Reading>,
    lease: Lease,
}

impl Fetch {
    pub fn operation(&self) -> &Operation {
        &self.op
    }

    /// Append the missing bytes, sync them and read the whole file back. The adapter gets the
    /// saved size and must request only the bytes after it. Then read the local file that this
    /// download replaces.
    pub fn run(
        mut self,
        cancelled: impl Fn() -> bool,
        write: impl FnOnce(&Operation, u64, &mut Stage<'_>) -> io::Result<()>,
    ) -> Fetched {
        let mut result = if self.complete {
            Reading::of(&mut self.stage, &cancelled)
        } else {
            self.append(&cancelled, write)
        };
        let mut old = None;
        if result.is_ok()
            && let Some(file) = &mut self.old
        {
            match Reading::of(file, &cancelled) {
                Ok(reading) => old = reading,
                Err(error) => result = Err(error),
            }
        }
        let mut others = Vec::new();
        for file in &mut self.others {
            if result.is_err() {
                break;
            }
            match Reading::of(file, &cancelled) {
                Ok(reading) => others.extend(reading),
                Err(error) => result = Err(error),
            }
        }
        let grew = self
            .stage
            .metadata()
            .is_ok_and(|meta| meta.len() > self.offset);
        Fetched {
            op: self.op,
            grew,
            result,
            old,
            others,
            lease: self.lease,
        }
    }
}

impl Fetch {
    fn append(
        &mut self,
        cancelled: impl Fn() -> bool,
        write: impl FnOnce(&Operation, u64, &mut Stage<'_>) -> io::Result<()>,
    ) -> io::Result<Option<Reading>> {
        let missing = self.op.content.size - self.offset;
        let mut stage = Stage::new(&mut self.stage, missing);
        let written = write(&self.op, self.offset, &mut stage);
        let synced = self.stage.sync_all();
        match written {
            Ok(()) => synced.and_then(|()| self.check(cancelled)),
            Err(error) => Err(failed_write(error, synced)),
        }
    }

    /// Wrong bytes never become right by resuming, so an automatic download starts over.
    fn check(&mut self, cancelled: impl Fn() -> bool) -> io::Result<Option<Reading>> {
        let reading = Reading::of(&mut self.stage, cancelled)?;
        let damaged = |reading: Reading| reading.content.version != self.op.content;
        if self.op.automatic() && reading.is_some_and(damaged) {
            self.stage.set_len(0)?;
            self.stage.sync_all()?;
            let kind = io::ErrorKind::InvalidData;
            return Err(io::Error::new(kind, StreamFailure(kind.into())));
        }
        Ok(reading)
    }
}

impl Fetched {
    pub fn operation(&self) -> &Operation {
        &self.op
    }
}

impl Profile {
    /// Reserve space and open the staged file of one download.
    pub fn start_fetch(
        &mut self,
        account: u64,
        id: &str,
        now: SystemTime,
        read: impl Fn() -> io::Result<Source>,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Started> {
        let op = self.operation(account, id)?;
        let automatic = op.automatic();
        let started = self.open_fetch(op, now, read, observe);
        started.map_err(|error| if automatic { unattended(error) } else { error })
    }

    fn open_fetch(
        &mut self,
        mut op: Operation,
        now: SystemTime,
        read: impl Fn() -> io::Result<Source>,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Started> {
        if matches!(op.change, Change::Rename { .. }) {
            let op = self.advance_local(op, Goal::Stage, now, read, observe)?;
            return Ok(Started::Settled(op));
        }
        if !self.admit(&mut op, Goal::Stage, now, &mut observe)? {
            return self.start_reading(op, now, read, observe);
        }
        self.journal.check_stage_claims(&op)?;
        let scratch = self.scratch(&op)?;
        let (source, poll) = self.inspect_local(&mut op, &scratch, now, &read, &mut observe)?;
        op.original(&self.seen, &poll)?;
        let stage = self.open_stage(&mut op, &scratch, &source, true, &mut observe)?;
        let meta = stage.metadata()?;
        let offset = meta.len();
        op.check_prefix(meta.ino(), offset, &source)?;
        self.check_space(&op, &scratch, offset)?;
        let old = op.replaced(&poll.dir)?;
        let lease = self.running.lease(&op.id, self.deadlines());
        Ok(Started::Fetch(Fetch {
            op,
            offset,
            stage,
            complete: false,
            old,
            others: Vec::new(),
            lease,
        }))
    }

    /// Publishing needs the bytes of the staged file and of the file that it replaces. After a
    /// restart, a worker reads both again.
    fn start_reading(
        &mut self,
        mut op: Operation,
        now: SystemTime,
        read: impl Fn() -> io::Result<Source>,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Started> {
        if op.cancelling() || (op.resumable_download() && op.claimed()) {
            self.running()?;
            let mut files = self.unread_files(&op)?.into_iter();
            let Some(stage) = files.next() else {
                if op.cancelling() {
                    return Ok(Started::Settled(op));
                }
                return self.undo_read(op).map(Started::Settled);
            };
            let lease = self.running.lease(&op.id, self.deadlines());
            return Ok(Started::Fetch(Fetch {
                offset: op.content.size,
                op,
                stage,
                complete: true,
                old: None,
                others: files.collect(),
                lease,
            }));
        }
        if !op.automatic() || !matches!(op.outcome, Outcome::Staged(_) | Outcome::Verified(_)) {
            return Ok(Started::Settled(op));
        }
        self.running()?;
        let scratch = self.scratch(&op)?;
        let seen = self.seen.reading(&scratch, &op.stage())?.is_some();
        let replaces = matches!(op.change, Change::Replace(_));
        if seen && (!replaces || self.running.replaced.contains_key(&op.id)) {
            return Ok(Started::Settled(op));
        }
        let (_, poll) = self.inspect_local(&mut op, &scratch, now, &read, &mut observe)?;
        op.original(&self.seen, &poll)?;
        let stage = open_file(&scratch, &op.stage())?;
        let old = op.replaced(&poll.dir)?;
        let lease = self.running.lease(&op.id, self.deadlines());
        Ok(Started::Fetch(Fetch {
            offset: op.content.size,
            op,
            stage,
            complete: true,
            old,
            others: Vec::new(),
            lease,
        }))
    }

    /// Record how a download ended. Verification and commit remain separate.
    pub fn finish_fetch(
        &mut self,
        fetched: Fetched,
        now: SystemTime,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Operation> {
        let automatic = fetched.op.automatic();
        let finished = self.close_fetch(fetched, now, observe);
        finished.map_err(|error| if automatic { unattended(error) } else { error })
    }

    fn close_fetch(
        &mut self,
        fetched: Fetched,
        now: SystemTime,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Operation> {
        let Fetched {
            op,
            grew,
            result,
            old,
            others,
            lease,
        } = fetched;
        drop(lease);
        let mut current = self.operation(op.directory.account, &op.id)?;
        if current != op {
            return Err(stale());
        }
        let reading = match result {
            Ok(reading) => reading,
            Err(error) => {
                if counts(&error, current.automatic()) {
                    if grew && current.retry.is_some_and(|retry| !retry.persists()) {
                        current.retry = None;
                    }
                    return self.defer_read(&mut current, now, error, &mut observe);
                }
                if current.claimed() {
                    let path = current.local_path();
                    let text = format!(
                        "The folder waits, because {} cannot be checked after an interrupted update: {error}",
                        path.display()
                    );
                    return Err(io::Error::new(error.kind(), text));
                }
                return Err(error);
            }
        };
        if let Some(reading) = reading {
            self.seen.learn(reading);
        }
        if current.cancelling() {
            // An unstable read needs backoff, not another immediate survey.
            if reading.is_none() || !self.unread_files(&current)?.is_empty() {
                return Err(stale());
            }
            return Ok(current);
        }
        let pending: BTreeSet<_> = self.journal.pending_requests().collect();
        self.running.replaced.retain(|id, _| pending.contains(id));
        if let Some(old) = old {
            self.seen.learn(old);
            self.running.replaced.insert(current.id.clone(), old);
        }
        for reading in others {
            self.seen.learn(reading);
        }
        if current.resumable_download() && current.claimed() {
            self.running()?;
            if !self.unread_files(&current)?.is_empty() {
                return Err(stale());
            }
            return self.undo_read(current);
        }
        if !matches!(current.outcome, Outcome::Allocated(_)) {
            return Ok(current);
        }
        let scratch = self.scratch(&current)?;
        scratch.sync_all()?;
        observe(Boundary::StageWritten)?;
        self.check_scratch(&current)?;
        current.outcome = Outcome::Staged(current.staged_copy(&self.seen, &scratch)?);
        current.retry = None;
        self.journal.save(&current, &mut observe)?;
        observe(Boundary::Staged)?;
        Ok(current)
    }
}

impl Profile {
    /// Undo an interrupted update whose files were all read, so that it can publish again.
    fn undo_read(&mut self, op: Operation) -> io::Result<Operation> {
        let (account, id) = (op.directory.account, op.id.clone());
        self.undo(op)?;
        let op = self.operation(account, &id)?;
        if matches!(
            (&op.change, op.outcome),
            (Change::Replace(_), Outcome::Verified(_))
        ) {
            let settings = Self::saved_settings(&self.active, account)?;
            let dir = op.destination(&self.root, &self.bindings, &settings)?;
            if let Some(old) = self.seen.reading(&dir, &op.mapping.local)? {
                self.running.replaced.insert(id, old);
            }
        }
        Ok(op)
    }
}

impl Operation {
    fn replaced(&self, dir: &File) -> io::Result<Option<File>> {
        match self.change {
            Change::Replace(_) if self.automatic() => open_file(dir, &self.mapping.local).map(Some),
            _ => Ok(None),
        }
    }
}

pub(super) fn open_file(dir: &File, name: &str) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    Ok(openat(dir, name, flags, Mode::empty())?.into())
}
