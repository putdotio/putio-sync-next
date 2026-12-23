//! Reads existing files on one thread, so that a plan can compare them with put.io.

use super::journal::Digests;
use crate::folders::{Outcome, Root, Stamp, read_existing};
use crate::planner::Verified;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const BATCH: usize = 256;
const SAVE_EVERY: Duration = Duration::from_secs(1);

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
}

type Key = (u64, String);

#[derive(Default)]
struct State {
    folders: BTreeMap<Key, Folder>,
    current: Option<(Key, Unread)>,
    /// The current file is no longer wanted. A stopped read is otherwise repeated.
    dropped: bool,
    held: bool,
    closed: bool,
    /// Finished, not saved yet.
    done: Vec<Digest>,
    failed: BTreeSet<(Vec<u8>, u64, Stamp)>,
    /// Finished since the last plan of their folder pair, which may still list them.
    finished: BTreeMap<Key, BTreeSet<(u64, Stamp)>>,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    cancel: AtomicBool,
    profile: PathBuf,
    digests: Digests,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save(&self) -> bool {
        let done = self.lock().done.clone();
        let saved = self.digests.save(&done).is_ok();
        if saved {
            self.lock().done.drain(..done.len());
        }
        saved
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
            if saved && !state.done.is_empty() {
                drop(state);
                saved = self.save();
                state = self.lock();
                continue;
            }
            state = self
                .wake
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
            saved = true;
        }
    }

    fn run(&self) {
        let mut last_save = Instant::now();
        while let Some((key, file, local, root)) = self.next() {
            let outcome = read_existing(&local, &self.profile, &root, &file, &self.cancel);
            let mut state = self.lock();
            state.current = None;
            let dropped = std::mem::take(&mut state.dropped);
            let scope = state.folders.get(&key).map(|folder| folder.scope.clone());
            if !dropped && !matches!(outcome, Outcome::Cancelled) {
                let finished = state.finished.entry(key.clone()).or_default();
                finished.insert((file.inode, file.stamp));
            }
            match (outcome, scope) {
                (Outcome::Read(content), Some(scope)) if !dropped => {
                    if state.done.is_empty() {
                        last_save = Instant::now();
                    }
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
                    state.failed.insert((scope, file.inode, file.stamp));
                }
                _ => (),
            }
            let full = state.done.len() >= BATCH || last_save.elapsed() >= SAVE_EVERY;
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
            }),
            thread: Mutex::new(None),
        }
    }

    /// Replace the unread files of one folder pair. A read that is still wanted continues.
    pub(super) fn want(&self, account: u64, name: &str, mut folder: Folder) -> io::Result<()> {
        let key = (account, name.to_owned());
        let mut state = self.shared.lock();
        if let Some(finished) = state.finished.remove(&key) {
            let unread = |file: &Unread| !finished.contains(&(file.inode, file.stamp));
            folder.files.retain(unread);
        }
        let empty = folder.files.is_empty();
        if let Some((current, file)) = &state.current
            && *current == key
        {
            let wanted = folder.files.iter().position(|other| other == file);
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
        Ok(())
    }

    /// Stop reading until released. The file being read starts again from its first byte.
    pub(super) fn hold(&self, held: bool) {
        let mut state = self.shared.lock();
        state.held = held;
        if held {
            self.shared.cancel.store(true, Ordering::Relaxed);
        } else {
            state.failed.clear();
        }
        drop(state);
        self.shared.wake.notify_one();
    }

    pub(super) fn clear(&self) {
        let mut state = self.shared.lock();
        state.folders.clear();
        state.finished.clear();
        state.failed.clear();
        state.dropped = true;
        self.shared.cancel.store(true, Ordering::Relaxed);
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
            .filter(|(at, ..)| at == scope)
            .map(|(_, inode, stamp)| (*inode, (*stamp, None)))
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
