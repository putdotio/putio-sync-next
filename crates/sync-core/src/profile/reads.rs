//! Reads existing files on one thread, so that a plan can compare them with put.io.

use super::journal::Digests;
use crate::folders::{Move, Outcome, Poll, Reason, Root, Stamp, read_existing};
use crate::planner::Verified;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const BATCH: usize = 256;
/// Reading a file this large may take minutes, so earlier results are saved first.
const LARGE: u64 = 64 * 1024 * 1024;
/// Another reader of the database makes a save fail at once.
const SAVE_ATTEMPTS: u32 = 5;
const SAVE_PAUSE: Duration = Duration::from_millis(50);
const SAVE_AGAIN: Duration = Duration::from_secs(5);
const SAVE_EVERY: Duration = Duration::from_secs(1);
/// The first plan after this tries again to read a file that could not be read.
const READ_AGAIN: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(60)
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Unread {
    pub path: PathBuf,
    pub inode: u64,
    pub stamp: Stamp,
}

/// What a finished read found.
#[derive(Clone, Debug)]
pub(crate) struct Digest {
    pub scope: Vec<u8>,
    pub inode: u64,
    pub stamp: Stamp,
    pub content: Verified,
}

/// The unread files of one folder pair.
pub(crate) struct Folder {
    pub scope: Vec<u8>,
    pub local: PathBuf,
    pub root: Root,
    pub files: VecDeque<Unread>,
    /// Only a read for this move can confirm it. A saved digest can be stale.
    pub moves: BTreeMap<u64, (Move, Check)>,
}

#[derive(Clone, Eq, PartialEq)]
pub(super) enum Check {
    Reading,
    Confirmed,
    Deferred(Option<Reason>),
}

type Key = (u64, String);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    Poll,
    Sweep,
}

#[derive(Default)]
struct State {
    #[cfg(test)]
    before: Option<(u64, Box<dyn FnOnce() + Send>)>,
    folders: BTreeMap<Key, Folder>,
    current: Option<(Key, Unread)>,
    /// The current file is no longer wanted. A stopped read is otherwise repeated.
    dropped: bool,
    held: bool,
    closed: bool,
    /// The last save failed.
    unsaved: bool,
    /// Finished, not saved yet.
    done: Vec<Digest>,
    failed: BTreeMap<(Vec<u8>, u64), (Stamp, Instant)>,
    /// Finished since the last plan of their folder pair, which may still list them.
    finished: BTreeMap<Key, BTreeSet<(u64, Stamp)>>,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    cancel: AtomicBool,
    profile: PathBuf,
    digests: Digests,
    #[cfg(test)]
    attempts: std::sync::atomic::AtomicUsize,
}

impl State {
    fn end_sweep(&mut self, key: &Key) -> bool {
        let Some(folder) = self.folders.get_mut(key) else {
            return false;
        };
        let current = self
            .current
            .as_ref()
            .is_some_and(|(pair, file)| pair == key && folder.moves.contains_key(&file.inode));
        self.dropped |= current;
        folder
            .files
            .retain(|file| !folder.moves.contains_key(&file.inode));
        folder.moves.clear();
        current
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save(&self) -> bool {
        let done = self.lock().done.clone();
        let mut result = self.digests.save(&done);
        for _ in 1..SAVE_ATTEMPTS {
            if result.is_ok() {
                break;
            }
            std::thread::sleep(SAVE_PAUSE);
            result = self.digests.save(&done);
        }
        let mut state = self.lock();
        let failed = std::mem::replace(&mut state.unsaved, result.is_err());
        match &result {
            Ok(()) => drop(state.done.drain(..done.len())),
            Err(error) if !failed => {
                eprintln!("Cannot save which files were read. A restart reads them again: {error}");
            }
            Err(_) => (),
        }
        result.is_ok()
    }

    /// Wait for the next file. `None` means the profile closed.
    fn next(&self) -> Option<(Key, Unread, PathBuf, Root)> {
        let mut saved = true;
        let mut state = self.lock();
        loop {
            if state.closed {
                drop(state);
                self.save();
                return None;
            }
            let first = state
                .folders
                .values()
                .find_map(|folder| folder.files.front());
            let waits = state.held || first.is_none_or(|file| file.stamp.size >= LARGE);
            if saved && waits && !state.done.is_empty() {
                drop(state);
                saved = self.save();
                state = self.lock();
                continue;
            }
            if !state.held {
                let next = state.folders.iter_mut().find_map(|(key, folder)| {
                    let file = folder.files.pop_front()?;
                    Some((key.clone(), file, folder.local.clone(), folder.root.clone()))
                });
                if let Some((key, file, ..)) = &next {
                    state.current = Some((key.clone(), file.clone()));
                    state.dropped = false;
                    self.cancel.store(false, Ordering::Relaxed);
                    return next;
                }
            }
            state = if saved {
                let wait = self.wake.wait(state);
                wait.unwrap_or_else(PoisonError::into_inner)
            } else {
                let wait = self.wake.wait_timeout(state, SAVE_AGAIN);
                wait.unwrap_or_else(PoisonError::into_inner).0
            };
            saved = true;
        }
    }

    fn run(&self) {
        let mut last_save = Instant::now();
        while let Some((key, file, local, root)) = self.next() {
            #[cfg(test)]
            self.attempts.fetch_add(1, Ordering::Relaxed);
            #[cfg(test)]
            {
                let before = self
                    .lock()
                    .before
                    .take_if(|(inode, _)| *inode == file.inode);
                if let Some((_, call)) = before {
                    call();
                }
            }
            let outcome = read_existing(&local, &self.profile, &root, &file, &self.cancel);
            let mut state = self.lock();
            state.current = None;
            let dropped = std::mem::take(&mut state.dropped);
            let scope = state.folders.get(&key).map(|folder| folder.scope.clone());
            if !dropped && !matches!(outcome, Outcome::Cancelled | Outcome::Unreadable) {
                let finished = state.finished.entry(key.clone()).or_default();
                finished.insert((file.inode, file.stamp));
            }
            match (outcome, scope) {
                (Outcome::Read(content), Some(scope)) if !dropped => {
                    if let Some(folder) = state.folders.get_mut(&key)
                        && let Some((next, check)) = folder.moves.get_mut(&file.inode)
                        && content == next.file.content
                    {
                        *check = Check::Confirmed;
                        continue;
                    }
                    if state.done.is_empty() {
                        last_save = Instant::now();
                    }
                    state.failed.remove(&(scope.clone(), file.inode));
                    state.done.push(Digest {
                        scope,
                        inode: file.inode,
                        stamp: file.stamp,
                        content,
                    });
                }
                (Outcome::Cancelled, _) if !dropped => {
                    if let Some(folder) = state.folders.get_mut(&key) {
                        folder.files.push_front(file);
                    }
                }
                (Outcome::Unreadable, Some(scope)) if !dropped => {
                    let failed = (file.stamp, Instant::now());
                    state.failed.insert((scope, file.inode), failed);
                }
                _ => (),
            }
            let batch = state.done.len() >= BATCH && !state.unsaved;
            let full = batch || last_save.elapsed() >= SAVE_EVERY;
            let due = full && !state.done.is_empty();
            drop(state);
            if due {
                self.save();
                last_save = Instant::now();
            }
        }
    }
}

/// The reader. Its thread starts with the first unread file and ends with the profile.
pub(super) struct Reads {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Reads {
    pub(super) fn new(profile: PathBuf, digests: Digests, held: bool) -> Self {
        let state = State {
            held,
            ..State::default()
        };
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(state),
                wake: Condvar::new(),
                cancel: AtomicBool::new(false),
                profile,
                digests,
                #[cfg(test)]
                attempts: Default::default(),
            }),
            thread: Mutex::new(None),
        }
    }

    /// Return whether any move waits for the reader.
    /// A read that is still wanted continues.
    pub(super) fn want(
        &self,
        account: u64,
        name: &str,
        mut folder: Folder,
        poll: &mut Poll,
        purpose: Purpose,
    ) -> io::Result<bool> {
        let key = (account, name.to_owned());
        let mut state = self.shared.lock();
        if let Some(finished) = state.finished.remove(&key) {
            let unread = |file: &Unread| !finished.contains(&(file.inode, file.stamp));
            folder.files.retain(unread);
        }
        let previous = state
            .folders
            .get(&key)
            .filter(|old| old.scope == folder.scope);
        let mut checking = false;
        for next in std::mem::take(&mut poll.moves.ready) {
            let inode = next.file.identity;
            let checked = previous
                .and_then(|old| old.moves.get(&inode))
                .filter(|(old, _)| *old == next);
            if purpose == Purpose::Poll && checked.is_none() {
                continue;
            }
            let check = checked.map_or(Check::Reading, |(_, check)| check.clone());
            match &check {
                Check::Reading => {
                    checking = true;
                    folder.files.push_back(Unread {
                        path: next.path.clone(),
                        inode,
                        stamp: next.stamp,
                    });
                }
                Check::Confirmed => poll.moves.ready.push(next.clone()),
                Check::Deferred(Some(reason)) => poll.moves.keep(&next, reason.clone()),
                Check::Deferred(None) => (),
            }
            folder.moves.insert(inode, (next, check));
        }
        folder.files.retain(|file| {
            let failed = state.failed.get(&(folder.scope.clone(), file.inode));
            failed.is_none_or(|(at, since)| *at != file.stamp || since.elapsed() >= READ_AGAIN)
        });
        let empty = folder.files.is_empty();
        if let Some((current, file)) = &state.current
            && *current == key
        {
            let same = previous
                .is_some_and(|old| old.moves.get(&file.inode) == folder.moves.get(&file.inode));
            let wanted = folder.files.iter().position(|other| same && other == file);
            if let Some(at) = wanted.filter(|_| !state.dropped) {
                folder.files.remove(at);
            } else {
                state.dropped = true;
                self.shared.cancel.store(true, Ordering::Relaxed);
            }
        }
        state.folders.insert(key, folder);
        drop(state);
        self.shared.wake.notify_one();
        let mut thread = self.thread.lock().unwrap_or_else(PoisonError::into_inner);
        if !empty && thread.is_none() {
            let shared = Arc::clone(&self.shared);
            let reader = std::thread::Builder::new().name("reader".into());
            *thread = Some(reader.spawn(move || shared.run())?);
        }
        Ok(checking)
    }

    pub(super) fn defer_move(&self, account: u64, name: &str, inode: u64, reason: Option<Reason>) {
        let mut state = self.shared.lock();
        if let Some(folder) = state.folders.get_mut(&(account, name.to_owned()))
            && let Some((_, check)) = folder.moves.get_mut(&inode)
        {
            *check = Check::Deferred(reason);
        }
    }

    pub(super) fn end_sweep(&self, account: u64, name: &str) {
        let mut state = self.shared.lock();
        if state.end_sweep(&(account, name.to_owned())) {
            self.shared.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Stop reading until released. The file being read starts again from its first byte.
    pub(super) fn hold(&self, held: bool) {
        let mut state = self.shared.lock();
        state.held = held;
        if held {
            for key in state.folders.keys().cloned().collect::<Vec<_>>() {
                state.end_sweep(&key);
            }
            self.shared.cancel.store(true, Ordering::Relaxed);
        } else {
            state.failed.clear();
        }
        drop(state);
        self.shared.wake.notify_one();
    }

    /// Simulate a mapped edit: both the saved digest and any outstanding check still fit.
    #[cfg(test)]
    pub(super) fn hide_stamp_change(
        &self,
        inode: u64,
        stamp: Stamp,
        old: Verified,
    ) -> io::Result<()> {
        let mut state = self.shared.lock();
        let folder = state.folders.get_mut(&(7, "films".into())).expect("a pair");
        if let Some((next, _)) = folder.moves.get_mut(&inode) {
            next.stamp = stamp;
        }
        let scope = folder.scope.clone();
        drop(state);
        self.shared.digests.save(&[Digest {
            scope,
            inode,
            stamp,
            content: old,
        }])
    }

    #[cfg(test)]
    pub(super) fn before_read(&self, inode: u64, call: impl FnOnce() + Send + 'static) {
        self.shared.lock().before = Some((inode, Box::new(call)));
    }

    #[cfg(test)]
    pub(super) fn attempts(&self) -> usize {
        self.shared.attempts.load(Ordering::Relaxed)
    }

    pub(super) fn busy(&self) -> bool {
        let state = self.shared.lock();
        let mut folders = state.folders.values();
        state.current.is_some() || folders.any(|folder| !folder.files.is_empty())
    }

    #[cfg(test)]
    pub(super) fn wait_idle(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state = self.shared.lock();
            let waiting = state
                .folders
                .values()
                .any(|folder| !folder.files.is_empty());
            if state.current.is_none() && !waiting {
                return;
            }
            drop(state);
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Drop the unread files of every other folder pair.
    pub(super) fn retain(&self, keep: impl Fn(u64, &str) -> bool) {
        let mut state = self.shared.lock();
        let keep = |key: &Key| keep(key.0, &key.1);
        state.folders.retain(|key, _| keep(key));
        state.finished.retain(|key, _| keep(key));
        if state.current.as_ref().is_some_and(|(key, _)| !keep(key)) {
            state.dropped = true;
            self.shared.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// The digest of one file that was read before.
    pub(super) fn saved(&self, scope: &[u8], inode: u64) -> io::Result<Option<(Stamp, Verified)>> {
        let state = self.shared.lock();
        let mut done = state.done.iter().rev();
        let found = done.find(|digest| digest.inode == inode && digest.scope == scope);
        if let Some(digest) = found {
            return Ok(Some((digest.stamp, digest.content)));
        }
        drop(state);
        self.shared.digests.one(scope, inode)
    }

    /// Everything known about the files of one folder. `None` marks a file that cannot be read.
    pub(super) fn known(
        &self,
        scope: &[u8],
    ) -> io::Result<BTreeMap<u64, (Stamp, Option<Verified>)>> {
        let state = self.shared.lock();
        let done: Vec<_> = state
            .done
            .iter()
            .filter(|digest| digest.scope == scope)
            .map(|digest| (digest.inode, (digest.stamp, Some(digest.content))))
            .collect();
        let failed: Vec<_> = state
            .failed
            .iter()
            .filter(|((at, _), _)| at == scope)
            .map(|((_, inode), (stamp, _))| (*inode, (*stamp, None)))
            .collect();
        drop(state);
        let mut known = self.shared.digests.load(scope)?;
        known.extend(failed);
        known.extend(done);
        Ok(known)
    }
}

impl Drop for Reads {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.cancel.store(true, Ordering::Relaxed);
        self.shared.wake.notify_one();
        let thread = self
            .thread
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(thread) = thread.take() {
            let _ = thread.join();
        }
    }
}
