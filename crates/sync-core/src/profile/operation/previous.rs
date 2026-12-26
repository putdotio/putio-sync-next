//! The versions that updates replaced. Each one stays in private storage for 30 days.

#[cfg(test)]
mod tests;

use super::{Change, Operation, Outcome, Profile, stale};
use crate::folders::{Reading, Stamp};
use crate::planner::Receipt;
use rustix::fs::{AtFlags, Mode, OFlags, openat, statat, unlinkat};
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io;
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
    pub pair: String,
    /// The file that the update replaced, below the paired folder.
    pub path: PathBuf,
    pub copy: PathBuf,
}

struct Worker {
    request: String,
    cancel: Arc<AtomicBool>,
    thread: JoinHandle<io::Result<Option<Reading>>>,
}

/// One pass a day over the versions that updates replaced.
#[derive(Default)]
pub(in crate::profile) struct Cleaning {
    last: Option<SystemTime>,
    queue: VecDeque<String>,
    worker: Option<Worker>,
    edited: BTreeMap<String, (Option<Stamp>, EditedVersion)>,
    #[cfg(test)]
    gate: Option<tests::Gate>,
}

impl Cleaning {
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
    Unreachable,
    /// Too young.
    Kept,
    /// Seen for the first time.
    New,
    Edited(Option<Stamp>),
    Expired(File),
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
            self.cleaning.queue = self.journal.previous().into();
        }
        let mut saves = 0;
        for _ in 0..LOOKS {
            let Some(request) = self.cleaning.queue.pop_front() else {
                return Ok(false);
            };
            let mut op = self.journal.get(&request)?.ok_or_else(stale)?;
            match self.find_previous(&op, now) {
                Ok(Found::Unreachable) => (),
                Ok(Found::Kept) => {
                    self.cleaning.edited.remove(&request);
                }
                Ok(Found::New) => {
                    self.cleaning.edited.remove(&request);
                    op.replaced_at = Some(now);
                    self.journal.annotate(&op)?;
                    saves += 1;
                    if saves == SAVES {
                        return Ok(true);
                    }
                }
                Ok(Found::Missing) => {
                    self.cleaning.edited.remove(&request);
                    self.journal.forget_previous(&request);
                }
                Ok(Found::Edited(stamp)) => self.keep_edited(&op, stamp)?,
                Ok(Found::Expired(mut file)) => {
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
    pub fn edited_versions(&self, account: u64) -> impl Iterator<Item = &EditedVersion> {
        let edited = self.cleaning.edited.values().map(|(_, edited)| edited);
        let edited = edited.filter(move |edited| edited.account == account);
        edited.filter(|edited| edited.copy.symlink_metadata().is_ok())
    }

    fn find_previous(&self, op: &Operation, now: SystemTime) -> io::Result<Found> {
        let Some((old, at)) = op.replaced_version() else {
            return Ok(Found::Unreachable);
        };
        let Ok(Some(folder)) = self.private_folder(op) else {
            return Ok(Found::Unreachable);
        };
        let name = op.backup();
        let entry = match statat(&folder, &name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) if matches!(self.private_folder(op), Ok(Some(_))) => {
                return Ok(Found::Missing);
            }
            Err(rustix::io::Errno::NOENT) => return Ok(Found::Unreachable),
            entry => entry?,
        };
        let stamp = Stamp::of(&entry);
        let known = self.cleaning.edited.get(&op.id);
        let same =
            |stamp: &Stamp| entry.st_ino == old.identity && stamp.size == old.content.version.size;
        if !stamp.as_ref().is_some_and(same) || known.is_some_and(|(at, _)| *at == stamp) {
            return Ok(Found::Edited(stamp));
        }
        let Some(at) = at else {
            return Ok(Found::New);
        };
        if !expired(at, now) {
            return Ok(Found::Kept);
        }
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let file = openat(&folder, name, flags, Mode::empty())?;
        Ok(Found::Expired(file.into()))
    }

    /// Delete a version that was read in full, if it is still that file in the recorded folder.
    fn finish_previous(
        &mut self,
        request: String,
        read: io::Result<Option<Reading>>,
        now: SystemTime,
    ) -> io::Result<()> {
        let op = self.journal.get(&request)?.ok_or_else(stale)?;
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
        let Some((old, Some(at))) = op.replaced_version() else {
            return Ok(());
        };
        if reading.receipt() != old {
            return self.keep_edited(&op, Some(reading.stamp));
        }
        self.cleaning.edited.remove(&request);
        let deleted = match self.private_folder(&op) {
            Ok(Some(folder)) if expired(at, now) => {
                delete_unchanged(&folder, &op.backup(), &reading)
            }
            _ => Ok(false),
        };
        match deleted {
            Ok(true) => self.journal.forget_previous(&request),
            Ok(false) => (),
            Err(error) => report(&op, &error),
        }
        Ok(())
    }

    fn keep_edited(&mut self, op: &Operation, stamp: Option<Stamp>) -> io::Result<()> {
        let account = op.directory.account;
        let folder = match &op.staging {
            None => self.root.clone(),
            Some(staging) => {
                let settings = Self::saved_settings(&self.active, account)?;
                let Some(pair) = settings.pairs.get(&op.directory.pair) else {
                    return Ok(());
                };
                pair.local.join(staging.name())
            }
        };
        let edited = EditedVersion {
            account,
            pair: op.directory.pair.clone(),
            path: op.local_path(),
            copy: folder.join(op.backup()),
        };
        self.cleaning.edited.insert(op.id.clone(), (stamp, edited));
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
        "Cannot delete the previous version of {}: {error}",
        path.display()
    );
}
