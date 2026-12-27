//! Private copies from finished and interrupted updates. Only finished updates expire.

#[cfg(test)]
mod tests;

use super::{Change, Operation, Outcome, Profile, stale};
use crate::folders::{Reading, Stamp};
use crate::planner::Receipt;
use rustix::fs::{AtFlags, Mode, OFlags, openat, statat, unlinkat};
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

const DAY: Duration = Duration::from_secs(24 * 3600);
const KEPT: Duration = Duration::from_secs(30 * 24 * 3600);
/// How many versions one step looks at. Looking never reads a file.
const LOOKS: usize = 64;
/// How many times one step saves. Each one syncs the journal.
const SAVES: usize = 4;

/// A copy in private storage that is no longer the version that an update replaced. Sync never
/// deletes it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditedVersion {
    pub account: u64,
    pub pair: Option<String>,
    /// The file that the update replaced, below the paired folder.
    pub path: PathBuf,
    pub copy: PathBuf,
    pub staged: bool,
}

struct Edit {
    stamp: Option<Stamp>,
    folder: (u64, u64),
    inode: u64,
    root: Vec<u8>,
    remote: u64,
    version: EditedVersion,
}

struct Check {
    id: String,
    reads: u8,
}

impl Check {
    fn new(id: String) -> Self {
        Self { id, reads: 0 }
    }
}

struct Worker {
    request: Check,
    cancel: Arc<AtomicBool>,
    thread: JoinHandle<io::Result<Option<Reading>>>,
}

/// One pass a day over the versions that updates replaced.
#[derive(Default)]
pub(in crate::profile) struct Cleaning {
    last: Option<SystemTime>,
    queue: VecDeque<Check>,
    worker: Option<Worker>,
    edited: BTreeMap<String, Edit>,
    #[cfg(test)]
    gate: Option<tests::Gate>,
}

impl Cleaning {
    pub(super) fn enqueue(&mut self, id: String) {
        if self.last.is_some() {
            self.queue.push_back(Check::new(id));
        }
    }

    pub(in crate::profile) fn cancel(&self) {
        if let Some(worker) = &self.worker {
            worker.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn begin(&mut self, now: SystemTime) -> bool {
        let day = |last| {
            let passed = now.duration_since(last);
            passed.unwrap_or_else(|error| error.duration()) >= DAY
        };
        let due = self.queue.is_empty() && self.last.is_none_or(day);
        if due {
            self.last = Some(now);
        }
        due
    }
}

impl Drop for Cleaning {
    fn drop(&mut self) {
        self.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.thread.join();
        }
    }
}

impl Operation {
    pub(in crate::profile) fn retained(&self) -> bool {
        self.automatic()
            && matches!(self.change, Change::Replace(_))
            && self.outcome == Outcome::Dropped
            && !self.reclaimable()
    }

    /// The version that this finished automatic update replaced, and when Sync first saw it.
    pub(in crate::profile) fn replaced_version(&self) -> Option<(Receipt, Option<SystemTime>)> {
        match (&self.change, self.outcome) {
            (Change::Replace(old), Outcome::Committed(_) | Outcome::Recovered(_))
                if self.automatic() =>
            {
                Some((*old, self.replaced_at))
            }
            _ => None,
        }
    }
}

enum Found {
    Missing,
    Skip,
    /// Too young.
    Kept,
    /// Seen for the first time.
    New,
    Edited(Option<Stamp>, u64),
    Read(File),
}

impl Profile {
    /// Take one short step towards deleting the versions that automatic updates replaced. The first
    /// pass that sees a version saves the time, and a pass 30 days later deletes it. A pass starts
    /// at most once a day. Another thread reads each file in full first. Return whether the pass
    /// continues, so that the caller comes back soon. The caller must not trust the local clock:
    /// a wrong `now` deletes files early.
    pub fn clean_previous(&mut self, now: SystemTime) -> io::Result<bool> {
        if self.runtime()?.1 {
            self.cleaning.cancel();
            return Ok(false);
        }
        if let Some(worker) = self.cleaning.worker.take() {
            if !worker.thread.is_finished() {
                self.cleaning.worker = Some(worker);
                return Ok(true);
            }
            let read = worker.thread.join();
            let read = read.unwrap_or_else(|_| Err(io::Error::other("The reader failed.")));
            self.finish_previous(worker.request, read, now)?;
        }
        if self.cleaning.begin(now) {
            let previous = self.journal.previous().into_iter();
            self.cleaning.queue = previous.chain(self.journal.all_retained()).map(Check::new).collect();
        }
        let mut saves = 0;
        for _ in 0..LOOKS {
            let Some(request) = self.cleaning.queue.pop_front() else {
                return Ok(false);
            };
            let mut op = self.journal.get(&request.id)?.ok_or_else(stale)?;
            let found = if op.retained() {
                self.inspect_retained(&op)
            } else {
                self.find_previous(&op, now)
            };
            match found {
                Ok(Found::Skip) => (),
                Ok(Found::Kept) => {
                    self.cleaning.edited.remove(&op.backup());
                }
                Ok(Found::New) => {
                    self.cleaning.edited.remove(&op.backup());
                    op.replaced_at = Some(now);
                    self.journal.annotate(&op)?;
                    saves += 1;
                    if saves == SAVES {
                        return Ok(true);
                    }
                }
                Ok(Found::Missing) => {
                    self.cleaning.edited.remove(&op.backup());
                    self.journal.forget_previous(&request.id);
                }
                Ok(Found::Edited(stamp, inode)) => self.keep_edited(&op, stamp, inode, false)?,
                // At most one read per possible private name, even under continuous writes.
                Ok(Found::Read(_)) if request.reads >= 2 => (),
                Ok(Found::Read(mut file)) => {
                    let cancel = Arc::new(AtomicBool::new(false));
                    let stop = Arc::clone(&cancel);
                    let reader = std::thread::Builder::new().name("previous".into());
                    let stopped = move || stop.load(Ordering::Relaxed);
                    #[cfg(test)]
                    let stopped =
                        tests::held(self.cleaning.gate.take(), file.try_clone()?, stopped);
                    let read = move || Reading::of(&mut file, stopped);
                    match reader.spawn(read) {
                        Ok(thread) => {
                            self.cleaning.worker = Some(Worker {
                                request,
                                cancel,
                                thread,
                            });
                            return Ok(true);
                        }
                        Err(error) => report(&op, &error),
                    }
                }
                Err(error) => report(&op, &error),
            }
        }
        Ok(true)
    }

    /// The copies of this account that a program edited after an update replaced them, as far as
    /// the last pass knows.
    pub fn edited_versions(&self, account: u64) -> impl Iterator<Item = EditedVersion> {
        let mut settings = None;
        self.cleaning.edited.values().filter_map(move |edit| {
            let version = &edit.version;
            if version.account != account {
                return None;
            }
            let folder = version.copy.parent()?.symlink_metadata().ok()?;
            if (folder.dev(), folder.ino()) != edit.folder {
                return None;
            }
            let entry = version.copy.symlink_metadata().ok()?;
            if !entry.is_file() || entry.dev() != folder.dev() || entry.ino() != edit.inode {
                return None;
            }
            let mut version = version.clone();
            let pair = version.pair.as_ref()?;
            let root = self
                .bindings
                .root(account, pair)
                .and_then(|root| root.key().ok());
            let settings =
                settings.get_or_insert_with(|| Self::saved_settings(&self.active, account).ok());
            if root.as_ref() != Some(&edit.root)
                || settings
                    .as_ref()
                    .and_then(|s| s.pairs.get(pair))
                    .is_none_or(|p| p.remote != edit.remote)
            {
                version.pair = None;
            }
            Some(version)
        })
    }

    /// Recovery can leave either file in private storage. Neither is eligible for deletion.
    fn inspect_retained(&mut self, op: &Operation) -> io::Result<Found> {
        let Change::Replace(old) = op.change else {
            return Err(stale());
        };
        let Ok(Some(folder)) = self.private_folder(op) else {
            return Ok(Found::Skip);
        };
        let mut present = false;
        for (name, staged) in [(op.backup(), false), (op.stage(), true)] {
            let entry = match statat(&folder, &name, AtFlags::SYMLINK_NOFOLLOW) {
                Err(rustix::io::Errno::NOENT) => {
                    self.cleaning.edited.remove(&name);
                    continue;
                }
                entry => entry?,
            };
            present = true;
            let stamp = Stamp::of(&entry);
            let expected = if staged {
                op.content
            } else {
                old.content.version
            };
            if stamp.is_some_and(|stamp| stamp.size == expected.size) {
                let Some(reading) = self.seen.reading(&folder, &name)? else {
                    let flags =
                        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
                    return Ok(Found::Read(
                        openat(&folder, name, flags, Mode::empty())?.into(),
                    ));
                };
                // A dropped request retains only the listed size and CRC of the download.
                let unchanged = if staged {
                    reading.content.version == expected
                } else {
                    reading.receipt() == old
                };
                if unchanged {
                    self.cleaning.edited.remove(&name);
                    continue;
                }
            }
            self.keep_edited(op, stamp, entry.st_ino, staged)?;
        }
        if !present && matches!(self.private_folder(op), Ok(Some(_))) {
            self.journal.forget_retained(op)?;
        }
        Ok(Found::Skip)
    }

    fn find_previous(&self, op: &Operation, now: SystemTime) -> io::Result<Found> {
        let Some((old, at)) = op.replaced_version() else {
            return Ok(Found::Skip);
        };
        let Ok(Some(folder)) = self.private_folder(op) else {
            return Ok(Found::Skip);
        };
        let name = op.backup();
        let entry = match statat(&folder, &name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) if matches!(self.private_folder(op), Ok(Some(_))) => {
                return Ok(Found::Missing);
            }
            Err(rustix::io::Errno::NOENT) => return Ok(Found::Skip),
            entry => entry?,
        };
        let stamp = Stamp::of(&entry);
        let known = self.cleaning.edited.get(&name);
        let same =
            |stamp: &Stamp| entry.st_ino == old.identity && stamp.size == old.content.version.size;
        if !stamp.as_ref().is_some_and(same) || known.is_some_and(|edit| edit.stamp == stamp) {
            return Ok(Found::Edited(stamp, entry.st_ino));
        }
        if matches!(op.outcome, Outcome::Recovered(_)) && !at.is_some_and(|at| expired(at, now)) {
            let Some(reading) = self.seen.reading(&folder, &name)? else {
                let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
                return Ok(Found::Read(openat(&folder, name, flags, Mode::empty())?.into()));
            };
            if reading.receipt() != old {
                return Ok(Found::Edited(Some(reading.stamp), reading.receipt().identity));
            }
        }
        let Some(at) = at else {
            return Ok(Found::New);
        };
        if !expired(at, now) {
            return Ok(Found::Kept);
        }
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let file = openat(&folder, name, flags, Mode::empty())?;
        Ok(Found::Read(file.into()))
    }

    /// Delete a version that was read in full, if it is still that file in the recorded folder.
    fn finish_previous(
        &mut self,
        mut request: Check,
        read: io::Result<Option<Reading>>,
        now: SystemTime,
    ) -> io::Result<()> {
        let op = self.journal.get(&request.id)?.ok_or_else(stale)?;
        let reading = match read {
            Ok(Some(reading)) => reading,
            Ok(None) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                self.cleaning.queue.push_front(request);
                return Ok(());
            }
            Err(error) => {
                report(&op, &error);
                return Ok(());
            }
        };
        if op.retained() || (matches!(op.outcome, Outcome::Recovered(_))
            && !op.replaced_at.is_some_and(|at| expired(at, now))) {
            self.seen.learn(reading);
            request.reads += 1;
            self.cleaning.queue.push_front(request);
            return Ok(());
        }
        let Some((old, Some(at))) = op.replaced_version() else {
            return Ok(());
        };
        if reading.receipt() != old {
            return self.keep_edited(&op, Some(reading.stamp), reading.receipt().identity, false);
        }
        self.cleaning.edited.remove(&op.backup());
        let deleted = match self.private_folder(&op) {
            Ok(Some(folder)) if expired(at, now) => {
                delete_unchanged(&folder, &op.backup(), &reading)
            }
            _ => Ok(false),
        };
        match deleted {
            Ok(true) => self.journal.forget_previous(&request.id),
            Ok(false) => (),
            Err(error) => report(&op, &error),
        }
        Ok(())
    }

    fn keep_edited(
        &mut self,
        op: &Operation,
        stamp: Option<Stamp>,
        inode: u64,
        staged: bool,
    ) -> io::Result<()> {
        let account = op.directory.account;
        let (directory, identity) = op.root();
        let owner = self.journal.scratch(&self.root)?;
        let folder = match &op.staging {
            None => (owner, self.root.clone()),
            Some(staging) => {
                let Some((root, path)) = self.known_root(&directory, identity)? else {
                    return Ok(());
                };
                (staging.open(&root, &owner)?, path.join(staging.name()))
            }
        };
        let meta = folder.0.metadata()?;
        let name = if staged { op.stage() } else { op.backup() };
        let version = EditedVersion {
            account,
            pair: Some(op.directory.pair.clone()),
            path: op.local_path(),
            copy: folder.1.join(&name),
            staged,
        };
        self.cleaning.edited.insert(
            name,
            Edit {
                stamp,
                folder: (meta.dev(), meta.ino()),
                inode,
                root: identity.to_vec(),
                remote: directory.parent,
                version,
            },
        );
        Ok(())
    }
}

/// A time in the future proves nothing.
fn expired(at: SystemTime, now: SystemTime) -> bool {
    now.duration_since(at).is_ok_and(|age| age >= KEPT)
}

fn delete_unchanged(folder: &File, name: &str, reading: &Reading) -> io::Result<bool> {
    if !reading.describes(folder, name)? {
        return Ok(false);
    }
    unlinkat(folder, name, AtFlags::empty())?;
    folder.sync_all()?;
    Ok(true)
}

fn report(op: &Operation, error: &io::Error) {
    let path = op.local_path();
    eprintln!(
        "Cannot check the private copy of {}: {error}",
        path.display()
    );
}
