//! Opens of folders. On macOS one can wait for the answer of the user, and on every system for a
//! drive or a network share, without end. So another thread opens, and the caller stops waiting.

use super::{Forbidden, forbid};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(1);
/// While another folder waits, so that many of them do not add up. A slow folder keeps [`LIMIT`].
const SHORT: Duration = Duration::from_millis(if cfg!(test) { 1000 } else { 100 });

struct State {
    /// Whether the caller of each running open stopped waiting for it.
    running: BTreeMap<PathBuf, bool>,
    /// The folders whose open came back after that.
    returned: BTreeSet<PathBuf>,
    /// The folders that need more than a moment to open, but less than [`LIMIT`].
    slow: BTreeSet<PathBuf>,
    waker: Option<Waker>,
}

static STATE: Mutex<State> = Mutex::new(State {
    running: BTreeMap::new(),
    returned: BTreeSet::new(),
    slow: BTreeSet::new(),
    waker: None,
});
static ENDED: Condvar = Condvar::new();
static BEFORE: OnceLock<fn(&Path)> = OnceLock::new();

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Call this before each open, in its thread. Only the lab uses it, to make a folder wait.
pub fn before_open(call: fn(&Path)) {
    let _ = BEFORE.set(call);
}

#[derive(Debug)]
struct Waits(String);

impl std::fmt::Display for Waits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Waits {}

pub(super) fn waits(path: &Path) -> io::Error {
    let advice = if cfg!(target_os = "macos") {
        "If macOS asks about \"sync-daemon\" on the screen, answer it. Otherwise check the drive or network share."
    } else {
        "Check the drive or network share."
    };
    let text = format!("{} does not open yet. {advice}", path.display());
    forbid(
        Forbidden::Waiting(path.to_owned(), advice),
        io::Error::other(Waits(text)),
    )
}

/// Whether a folder did not open in time. This says nothing about what is in it, or whether it is
/// still there.
pub fn is_waiting(error: &io::Error) -> bool {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(this) = cause {
        let inner = this
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref);
        if inner.is_some_and(|inner| inner.is::<Waits>()) {
            return true;
        }
        cause = this.source();
    }
    false
}

/// Run `open` in its own thread, at most one for each path. A result after the limit is dropped.
pub(super) fn open<T: Send + 'static>(
    path: &Path,
    open: impl FnOnce(&Path) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let current = |state: &mut State| state.running.get(path) == Some(&false);
    let ended = ENDED.wait_timeout_while(state(), LIMIT, current);
    let mut state = ended.unwrap_or_else(PoisonError::into_inner).0;
    if state.running.contains_key(path) {
        return Err(waits(path));
    }
    let others_wait = state.running.values().any(|late| *late);
    let limit = if others_wait && !state.slow.contains(path) {
        SHORT
    } else {
        LIMIT
    };
    let (send, receive) = mpsc::sync_channel(1);
    let place = path.to_owned();
    let thread = std::thread::Builder::new().name("open".into());
    thread.spawn(move || {
        let start = Instant::now();
        if let Some(before) = BEFORE.get() {
            before(&place);
        }
        let result = open(&place);
        let slow = (SHORT / 2..LIMIT).contains(&start.elapsed());
        let mut state = self::state();
        if slow && result.is_ok() {
            state.slow.insert(place.clone());
        }
        if state.running.remove(&place) == Some(true) {
            state.returned.insert(place);
            if let Some(waker) = state.waker.take() {
                waker.wake();
            }
        } else {
            let _ = send.send(result);
        }
        drop(state);
        ENDED.notify_all();
    })?;
    state.running.insert(path.to_owned(), false);
    drop(state);
    match receive.recv_timeout(limit) {
        Ok(result) => result,
        Err(RecvTimeoutError::Disconnected) => Err(waits(path)),
        Err(RecvTimeoutError::Timeout) => {
            let mut state = self::state();
            // It can have ended just now.
            receive.try_recv().unwrap_or_else(|_| {
                state.running.insert(path.to_owned(), true);
                state.slow.remove(path);
                Err(waits(path))
            })
        }
    }
}

/// The folders that opened, or failed to, after their caller stopped waiting.
pub fn returned() -> BTreeSet<PathBuf> {
    std::mem::take(&mut state().returned)
}

/// Ready while [`returned`] has a folder.
pub fn poll_returned(cx: &mut Context<'_>) -> Poll<()> {
    let mut state = state();
    if !state.returned.is_empty() {
        return Poll::Ready(());
    }
    state.waker = Some(cx.waker().clone());
    Poll::Pending
}
