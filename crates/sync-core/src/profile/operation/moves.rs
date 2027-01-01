//! Scheduled moves must survive the loss of a syscall reply. Direct surveys retain their
//! synchronous, observable recovery boundaries.

use super::removals::Listing;
use super::{Boundary, Profile, Source, stale, unattended};
use crate::filenames::Directory;
use crate::folders::{
    Catalog, Mode, Move, Moves, Poll, Reason, Stamp, Subfolder, Successor, descendant,
    directory_key, open_folder,
};
#[cfg(feature = "lab")]
use crate::profile::MoveEvent;
use crate::profile::journal::{Armed, MoveReservation};
use crate::profile::reads::Digest;
use rustix::fs::{AtFlags, Dir, RenameFlags, renameat_with, statat};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, atomic::Ordering};
use std::task::{Context, Poll as Ready, Waker};

/// How many files one survey moves at most, so that commands and downloads get their turn.
pub(super) const MOVES: usize = 16;

/// Candidates only. The next file needs a fresh reservation and all the usual
/// checks, and cannot proceed until verification commits this attempt.
pub(in crate::profile) struct MovePlan {
    root: Directory,
    identity: Vec<u8>,
    listing: std::sync::Weak<Catalog>,
    revision: u64,
    epoch: u64,
    cursor: u64,
    waiting: Option<String>,
    ready: Vec<Move>,
    parents: [Vec<u8>; 2],
}

struct Parents {
    keys: [Vec<u8>; 2],
    cached: bool,
}

struct Batch<'a> {
    root: &'a Directory,
    identity: &'a [u8],
    scope: &'a [u8],
    moves: &'a mut Moves,
    parents: Option<&'a [Vec<u8>; 2]>,
}

#[cfg(feature = "lab")]
static MOVE: std::sync::OnceLock<fn(u64, MoveEvent)> = std::sync::OnceLock::new();

struct Location {
    root: PathBuf,
    bindings: crate::folders::Bindings,
    settings: crate::folders::Settings,
    claim: MoveReservation,
    cached: bool,
    #[cfg(test)]
    fault: Option<RenameFault>,
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) enum RenameFault {
    Local(rustix::io::Errno, fn(&Path) -> io::Result<()>),
    Remote(rustix::io::Errno),
}

#[cfg(test)]
thread_local! {
    pub(super) static RENAME_FAULT: std::cell::Cell<Option<RenameFault>> = const { std::cell::Cell::new(None) };
}

// A case-only rename can leave both the directory key and a lookup by the
// previous name unchanged. The comparison uses the spelling on disk.
fn listed_path(root: &File, path: &Path) -> io::Result<bool> {
    let mut dir = root.try_clone()?;
    let mut parts = path.iter().peekable();
    while let Some(name) = parts.next() {
        let mut listed = false;
        for entry in Dir::read_from(&dir)? {
            if entry?.file_name().to_bytes() == name.as_bytes() {
                listed = true;
                break;
            }
        }
        if !listed {
            return Ok(false);
        }
        if parts.peek().is_some() {
            dir = descendant(&dir, Path::new(name))?;
        }
    }
    Ok(true)
}

impl Location {
    fn root(&self) -> io::Result<File> {
        self.bindings.recovery_root(
            &self.root,
            &self.settings,
            &self.claim.root,
            &self.claim.identity,
        )
    }

    fn parents(&self) -> io::Result<[File; 2]> {
        let claim = &self.claim;
        let dir = self.root()?;
        let open = if self.cached { open_folder } else { descendant };
        let old = open(&dir, claim.from.parent().ok_or_else(stale)?)?;
        let new = open(&dir, claim.to.parent().ok_or_else(stale)?)?;
        if [directory_key(&old)?, directory_key(&new)?] != claim.parents {
            return Err(stale());
        }
        Ok([old, new])
    }

    fn names(&self) -> io::Result<(&str, &str)> {
        fn leaf(path: &Path) -> io::Result<&str> {
            path.file_name().and_then(|n| n.to_str()).ok_or_else(stale)
        }
        Ok((leaf(&self.claim.from)?, leaf(&self.claim.to)?))
    }

    // Only the worker enumerates names. Reopen both parents after the read:
    // a marker, a replacement directory or an edit can arrive while it runs.
    fn cached_ready(&self, to: &File, stamp: Stamp) -> io::Result<bool> {
        let (name, target) = self.names()?;
        let root = self.root()?;
        let folder = self.claim.to.parent().ok_or_else(stale)?;
        if !listed_path(&root, &self.claim.from)? || !listed_path(&root, folder)? {
            return Ok(false);
        }
        let folded = crate::filenames::key(target);
        for entry in Dir::read_from(to)? {
            let entry = entry?;
            let local = entry.file_name().to_str().map_err(|_| stale())?;
            if crate::filenames::key(local) == folded {
                return Ok(false);
            }
        }
        let [from, to] = self.parents()?;
        Ok(
            is_file(&from, name, self.claim.expected.identity)? == Some(stamp)
                && absent(&to, target)?,
        )
    }

    fn rename(&self, [from, to]: [File; 2], stamp: Stamp) -> io::Result<Reply> {
        let (name, target) = self.names()?;
        #[cfg(feature = "lab")]
        event(&self.claim, MoveEvent::BeforeRename);
        if self.cached && !matches!(self.cached_ready(&to, stamp), Ok(true)) {
            #[cfg(feature = "lab")]
            event(&self.claim, MoveEvent::Returned);
            return Ok(Reply::NotSubmitted);
        }
        let call = || renameat_with(&from, name, &to, target, RenameFlags::NOREPLACE);
        #[cfg(test)]
        let result = match self.fault {
            Some(RenameFault::Local(error, change)) => {
                change(&self.settings.pairs[&self.claim.root.pair].local)?;
                Err(error)
            }
            Some(RenameFault::Remote(error)) => Err(error),
            None => call(),
        };
        #[cfg(not(test))]
        let result = call();
        #[cfg(feature = "lab")]
        event(&self.claim, MoveEvent::Returned);
        match result {
            Ok(()) => Ok(Reply::Moved),
            Err(error) if self.definitive(error, &from, &to) => {
                let error = crate::folders::write_error(error);
                if self.unchanged(stamp)? {
                    Ok(Reply::Unmoved(error))
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(crate::folders::write_error(error)),
        }
    }

    fn unchanged(&self, stamp: Stamp) -> io::Result<bool> {
        let [from, to] = self.parents()?;
        let (name, target) = self.names()?;
        let file = self.claim.expected;
        let original = || is_file(&from, name, file.identity);
        if original()? != Some(stamp) || crate::folders::receipt(&from, name)? != Some(file) {
            return Ok(false);
        }
        self.parents()?;
        Ok(original()? == Some(stamp) && absent(&to, target)?)
    }

    fn verify(&self) -> io::Result<Reply> {
        let claim = &self.claim;
        #[cfg(feature = "lab")]
        event(claim, MoveEvent::Verifying);
        let [from, to] = self.parents()?;
        let (name, target) = self.names()?;
        let file = claim.expected;
        from.sync_all()?;
        if claim.parents[0] != claim.parents[1] {
            to.sync_all()?;
        }
        let stamp = is_file(&to, target, file.identity)?.ok_or_else(stale)?;
        if crate::folders::receipt(&to, target)? != Some(file) {
            return Err(stale());
        }
        self.parents()?;
        if is_file(&to, target, file.identity)? != Some(stamp) || !absent(&from, name)? {
            return Err(stale());
        }
        Ok(Reply::Verified(Digest {
            scope: claim.identity.clone(),
            inode: file.identity,
            stamp,
            content: file.content,
        }))
    }
    // A network server can report a retry's error after committing the initial request.
    fn definitive(&self, error: rustix::io::Errno, from: &File, to: &File) -> bool {
        use rustix::io::Errno;
        #[cfg(target_os = "linux")]
        fn local(dir: &File) -> bool {
            // ext2/3/4, XFS, Btrfs and tmpfs. In particular, exclude FUSE and overlay.
            rustix::fs::fstatfs(dir).is_ok_and(|fs| {
                matches!(
                    fs.f_type as u32,
                    0xef53 | 0x58465342 | 0x9123683e | 0x01021994
                )
            })
        }
        #[cfg(target_os = "macos")]
        fn local(dir: &File) -> bool {
            rustix::fs::fstatfs(dir).is_ok_and(|fs| {
                fs.f_flags & libc::MNT_LOCAL as u32 != 0
                    && fs
                        .f_fstypename
                        .map(|c| c.cast_unsigned())
                        .starts_with(b"apfs\0")
            })
        }
        let local = || local(from) && local(to);
        #[cfg(test)]
        let local = || match self.fault {
            Some(RenameFault::Local(..)) => true,
            Some(RenameFault::Remote(_)) => false,
            None => local(),
        };
        matches!(
            error,
            Errno::ACCESS | Errno::PERM | Errno::ROFS | Errno::XDEV | Errno::NOSPC | Errno::DQUOT
        ) && local()
    }
}

#[test]
fn a_cached_path_requires_the_listed_spelling_of_every_component() -> io::Result<()> {
    let local = tempfile::tempdir()?;
    let root = File::open(local.path())?;
    std::fs::create_dir_all(local.path().join("new/season"))?;
    std::fs::write(local.path().join("new/season/film"), b"mine")?;
    assert!(listed_path(&root, Path::new("new/season/film"))?);
    for changed in ["NEW/season/film", "new/SEASON/film", "new/season/FILM"] {
        assert!(!listed_path(&root, Path::new(changed))?, "{changed}");
    }
    Ok(())
}

#[cfg(feature = "lab")]
fn event(claim: &MoveReservation, at: MoveEvent) {
    if let Some(event) = MOVE.get() {
        event(claim.expected.identity, at);
    }
}

enum Reply {
    Moved,
    NotSubmitted,
    Unmoved(io::Error),
    Verified(Digest),
}

#[derive(Default)]
struct Completion {
    state: Mutex<Signal>,
    ready: Condvar,
}

#[derive(Default)]
struct Signal {
    reply: Option<io::Result<Reply>>,
    waker: Option<Waker>,
}

/// A wakeup only. The daemon cannot consume the reply outside its Profile.
#[derive(Clone, Default)]
pub struct MoveWake(Arc<Completion>);

impl MoveWake {
    pub fn poll(&self, cx: &mut Context<'_>) -> Ready<()> {
        let mut state = self.0.state.lock().unwrap();
        if state.reply.is_some() {
            return Ready::Ready(());
        }
        state.waker = Some(cx.waker().clone());
        Ready::Pending
    }
}

pub(in crate::profile) struct Worker {
    wake: MoveWake,
    account: u64,
    pair: String,
    attempt: String,
    epoch: u64,
    revision: u64,
    armed: Option<Armed>,
}

impl Profile {
    fn location(&self, claim: MoveReservation) -> io::Result<Location> {
        Ok(Location {
            cached: false,
            #[cfg(test)]
            fault: RENAME_FAULT.take(),
            root: self.root.clone(),
            bindings: self.bindings.clone(),
            settings: Self::saved_settings(&self.active, claim.root.account)?,
            claim,
        })
    }

    pub fn move_wake(&self) -> Option<MoveWake> {
        self.moving.as_ref().map(|w| w.wake.clone())
    }

    fn submit(
        &mut self,
        location: Location,
        rename: Option<(Armed, [File; 2], Stamp)>,
    ) -> io::Result<()> {
        let claim = &location.claim;
        let (armed, work) = match rename {
            Some((armed, parents, stamp)) => (Some(armed), Some((parents, stamp))),
            None => (None, None),
        };
        let worker = Worker {
            wake: MoveWake::default(),
            account: claim.root.account,
            pair: claim.root.pair.clone(),
            attempt: claim.attempt.clone(),
            epoch: self.move_epoch.load(Ordering::Relaxed),
            revision: self.revision,
            armed,
        };
        let wake = worker.wake.clone();
        // Thread creation is the irrevocable handoff, serialized with Stop. No queue.
        let started = std::thread::Builder::new()
            .name("sync-move".into())
            .spawn(move || {
                // Only worker-owned copies unwind. A panic conveys no terminal evidence.
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || match work {
                        Some((parents, stamp)) => location.rename(parents, stamp),
                        None => location.verify(),
                    }))
                    .unwrap_or_else(|_| Err(io::Error::other("Move worker failed.")));
                let waker = {
                    let mut state = wake.0.state.lock().unwrap();
                    state.reply = Some(result);
                    state.waker.take()
                };
                wake.0.ready.notify_one();
                if let Some(waker) = waker {
                    waker.wake();
                }
            });
        if let Err(error) = started {
            if let Some(armed) = worker.armed {
                self.journal.release_unmoved(armed)?;
            }
            return Err(error);
        }
        self.moving = Some(worker);
        Ok(())
    }

    /// Drain one worker on the owner thread, even after Stop or sign-out. Only
    /// a currently running account may publish a verification result.
    pub fn settle_move(&mut self, account: Option<u64>) -> Option<(u64, String, io::Result<()>)> {
        self.settle_move_with(account, &mut |_| Ok(()))
    }

    /// Only this owner can record a submitted rename. Verification can restart
    /// from the journal and must not delay shutdown.
    pub fn drain_move(&mut self, limit: std::time::Duration) -> io::Result<()> {
        let Some(worker) = self.moving.as_ref().filter(|w| w.armed.is_some()) else {
            return Ok(());
        };
        if !limit.is_zero() {
            #[cfg(feature = "lab")]
            if let Some(claim) = self.journal.reserved_move(worker.account, &worker.pair) {
                event(claim, MoveEvent::WaitingForReply);
            }
            let completion = &worker.wake.0;
            let state = completion.state.lock().unwrap();
            let (_state, _) = completion
                .ready
                .wait_timeout_while(state, limit, |s| s.reply.is_none())
                .unwrap();
        }
        self.settle_move(None)
            .map_or(Ok(()), |(_, _, result)| result)
    }

    pub(in crate::profile) fn settle_move_with(
        &mut self,
        account: Option<u64>,
        observe: &mut impl FnMut(Boundary) -> io::Result<()>,
    ) -> Option<(u64, String, io::Result<()>)> {
        let result = self
            .moving
            .as_ref()?
            .wake
            .0
            .state
            .lock()
            .unwrap()
            .reply
            .take()?;
        let worker = self.moving.take()?;
        let result = result.and_then(|reply| match (worker.armed, reply) {
            (Some(armed), Reply::NotSubmitted) => {
                self.move_plan = None;
                self.journal.release_unmoved(armed)
            }
            (Some(armed), Reply::Moved) => {
                self.journal.acknowledge_move(
                    &self.root,
                    armed,
                    #[cfg(test)]
                    observe,
                )?;
                observe(Boundary::Moved)
            }
            (Some(armed), Reply::Unmoved(error)) => {
                let claim = self
                    .journal
                    .reserved_move(worker.account, &worker.pair)
                    .ok_or_else(stale)?;
                let inode = claim.expected.identity;
                self.journal.release_unmoved(armed)?;
                self.reads
                    .defer_move(worker.account, &worker.pair, inode, Some(failed(error)));
                Ok(())
            }
            (None, Reply::Verified(digest)) => {
                if account != Some(worker.account)
                    || worker.revision != self.revision
                    || worker.epoch != self.move_epoch.load(Ordering::Relaxed)
                {
                    return Ok(());
                }
                self.running()?;
                let plan = self.move_plan.take();
                let cursor = self.runtime()?.0;
                self.journal
                    .finish_move(&digest, &worker.attempt, observe)?;
                if let Some(mut plan) = plan
                    && plan.waiting.as_ref() == Some(&worker.attempt)
                    && plan.cursor == cursor
                {
                    plan.waiting = None;
                    plan.cursor = self.runtime()?.0;
                    self.move_plan = Some(plan);
                }
                Ok(())
            }
            _ => Err(stale()),
        });
        Some((worker.account, worker.pair, result))
    }

    fn scheduled_move(
        &mut self,
        key: &[u8],
        file: &Move,
        mut next: Successor,
        parents: &Parents,
        current: impl FnOnce() -> bool,
        observe: &mut impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<bool> {
        let name = file
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(stale)?;
        let target = file.mapping.local.as_str();
        next.over = next.over.filter(|&id| {
            self.journal
                .last_download(key, id)
                .is_some_and(|op| !op.is_removed())
        });
        let ops = self.records(key, vec![next])?;
        let op = ops.last().ok_or_else(stale)?;
        let (root, identity) = op.root();
        let claim = MoveReservation {
            attempt: crate::folders::nonce()?,
            root: root.clone(),
            identity: identity.to_owned(),
            revision: self.revision,
            from: file.path.clone(),
            to: file.folder.join(target),
            parents: parents.keys.clone(),
            file: file.id,
            expected: file.file,
            records: ops,
            returned: false,
        };
        let mut location = self.location(claim)?;
        location.cached = parents.cached;
        let Some(armed) = self.journal.reserve_move(location.claim.clone())? else {
            return Ok(false);
        };
        self.planned = None;
        self.proposals.clear();
        observe(Boundary::Moving)?;
        #[cfg(feature = "lab")]
        event(&location.claim, MoveEvent::BeforeCheck);
        let eligible = location.parents().and_then(|parents| {
            // OverlayFS does not identify its backing store. Refuse read-only
            // parents while we can still prove that no request was submitted.
            for parent in &parents {
                if parent.metadata()?.permissions().readonly() {
                    let error = crate::folders::write_error(rustix::io::Errno::ACCESS);
                    let root = &location.claim.root;
                    self.reads.defer_move(
                        root.account,
                        &root.pair,
                        file.file.identity,
                        Some(failed(error)),
                    );
                    return Ok(None);
                }
            }
            let same = is_file(&parents[0], name, file.file.identity)? == Some(file.stamp)
                && absent(&parents[1], target)?;
            self.running()?;
            Ok((same && current()).then_some(parents))
        });
        match eligible {
            Ok(Some(parents)) => {
                self.submit(location, Some((armed, parents, file.stamp)))?;
            }
            other => {
                self.journal.release_unmoved(armed)?;
                #[cfg(feature = "lab")]
                event(&location.claim, MoveEvent::Returned);
                other?;
            }
        }
        Ok(true)
    }

    pub(super) fn verify_move(&mut self, account: u64, pair: &str) -> io::Result<()> {
        let Some(claim) = self
            .journal
            .reserved_move(account, pair)
            .filter(|c| c.returned)
        else {
            return self.journal.check_pair(account, pair);
        };
        self.submit(self.location(claim.clone())?, None)
    }

    /// Let the offline lab delay a checked rename at the syscall boundary.
    #[cfg(feature = "lab")]
    pub fn observe_move(call: fn(u64, MoveEvent)) {
        MOVE.set(call).unwrap();
    }
}

fn failed(error: io::Error) -> Reason {
    Reason::Failed(unattended(error).to_string())
}

fn absent(dir: &File, name: &str) -> io::Result<bool> {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(rustix::io::Errno::NOENT) => Ok(true),
        Err(error) => Err(error.into()),
        Ok(_) => Ok(false),
    }
}

/// The same file at another name.
fn is_file(dir: &File, name: &str, inode: u64) -> io::Result<Option<Stamp>> {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
        Ok(entry) => Ok(Stamp::of(&entry).filter(|_| entry.st_ino == inode)),
    }
}

/// Rename a checked file without replacing anything. `None` when it changed since the check or its
/// new name is taken.
fn rename(
    (from, name): (&File, &str),
    (to, target): (&File, &str),
    next: &Move,
) -> io::Result<Option<Stamp>> {
    let inode = next.file.identity;
    #[cfg(feature = "lab")]
    if let Some(event) = MOVE.get() {
        event(inode, MoveEvent::BeforeRename);
    }
    match renameat_with(from, name, to, target, RenameFlags::NOREPLACE) {
        Err(rustix::io::Errno::EXIST | rustix::io::Errno::NOENT) => return Ok(None),
        result => result.map_err(crate::folders::write_error)?,
    }
    let moved = is_file(to, target, inode)?
        .filter(|now| (now.size, now.modified) == (next.stamp.size, next.stamp.modified));
    if moved.is_none() {
        // Somebody changed the file after the check. An edited file stays where it was.
        #[cfg(feature = "lab")]
        if let Some(event) = MOVE.get() {
            event(inode, MoveEvent::BeforeReverse);
        }
        let _ = renameat_with(to, target, from, name, RenameFlags::NOREPLACE);
    }
    Ok(moved)
}

impl Profile {
    /// Move some files to the place that put.io lists, then record them together. Return the files
    /// that moved.
    pub(super) fn move_files(
        &mut self,
        key: &[u8],
        scan: &mut Poll,
        listing: &Listing<'_>,
        read: &impl Fn() -> io::Result<Source>,
        observe: &mut impl FnMut(Boundary) -> io::Result<()>,
        scheduled: bool,
    ) -> io::Result<BTreeSet<u64>> {
        let batch = Batch {
            root: &scan.baseline.directory,
            identity: &scan.identity,
            scope: &scan.scope,
            moves: &mut scan.moves,
            parents: None,
        };
        self.move_batch(key, batch, listing, read, observe, scheduled)
    }

    pub(super) fn continue_moves(
        &mut self,
        pair: &str,
        listing: &Listing<'_>,
        read: &impl Fn() -> io::Result<Source>,
        observe: &mut impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<bool> {
        if self.moving.is_some() || !self.move_plan.as_ref().is_some_and(|p| p.root.pair == pair) {
            return Ok(false);
        }
        let plan = self.move_plan.take().unwrap();
        let catalog = &listing.source.catalog;
        if plan.waiting.is_some()
            || plan.listing.as_ptr() != Arc::as_ptr(catalog)
            || plan.revision != self.revision
            || plan.epoch != self.move_epoch.load(Ordering::Relaxed)
            || plan.cursor != self.runtime()?.0
        {
            return Ok(false);
        }
        self.journal.check_pair(catalog.account(), pair)?;
        self.available_settings(catalog, pair)?;
        let key = crate::profile::journal::scope(&plan.root, &plan.identity)?;
        let mut moves = Moves::default();
        moves.ready = plan.ready;
        let batch = Batch {
            root: &plan.root,
            identity: &plan.identity,
            scope: &plan.identity,
            moves: &mut moves,
            parents: Some(&plan.parents),
        };
        self.move_batch(&key, batch, listing, read, observe, true)?;
        Ok(self.unresolved_move(catalog.account(), pair))
    }

    fn move_batch(
        &mut self,
        key: &[u8],
        scan: Batch<'_>,
        listing: &Listing<'_>,
        read: &impl Fn() -> io::Result<Source>,
        observe: &mut impl FnMut(Boundary) -> io::Result<()>,
        scheduled: bool,
    ) -> io::Result<BTreeSet<u64>> {
        let source = listing.source;
        let pending = listing.pending;
        let current = |next: &Move| !pending(next.id) && !next.over.is_some_and(pending);
        let mut ready = std::mem::take(&mut scan.moves.ready);
        // The same survey can have recorded an older deletion of the file after its scan.
        ready.retain(|next| {
            let known = self.journal.last_download(key, next.id);
            current(next)
                && known.is_some_and(|op| !op.is_removed() && op.receipt() == Some(next.file))
        });
        if ready.is_empty() || !self.journal.can_resume(key) {
            return Ok(BTreeSet::new());
        }
        let root = scan.root;
        if read()?.catalog != source.catalog {
            return Err(stale());
        }
        let settings = Self::saved_settings(&self.active, root.account)?;
        let open = self
            .bindings
            .open(&self.root, &settings, root.account, &root.pair);
        let (binding, dir) = open?;
        if binding.key()? != scan.identity || settings.pairs[&root.pair].mode != Mode::Download {
            return Err(stale());
        }
        let mut folders = BTreeMap::<PathBuf, (File, Vec<u8>)>::new();
        let (mut moved, mut digests) = (Vec::new(), Vec::new());
        let mut changed = BTreeMap::<u64, File>::new();
        let mut refused = BTreeSet::new();
        let mut ready = ready.into_iter().peekable();
        let mut keep = |profile: &Self, next: &Move, reason: Reason| {
            profile.reads.defer_move(
                root.account,
                &root.pair,
                next.file.identity,
                Some(reason.clone()),
            );
            scan.moves.keep(next, reason);
        };
        // A step creates folders only for its own files.
        while moved.is_empty() && ready.peek().is_some() {
            let (mut batch, mut files) = (Vec::new(), BTreeMap::new());
            // Give the owner a turn between durable attempts. A direct survey can still
            // group its synchronous moves and record them together.
            let limit = if scheduled { 1 } else { MOVES };
            while batch.len() < limit
                && let Some(next) = ready.next()
            {
                if refused.contains(&next.folder) && !self.journal.is_restoring(key, next.id) {
                    keep(self, &next, Reason::FolderRemoved);
                    continue;
                }
                if let Some(parents) = scan.parents {
                    // Only a fresh comparison may authorize creating a folder.
                    let Ok(to) = open_folder(&dir, &next.folder) else {
                        return Ok(BTreeSet::new());
                    };
                    let at = directory_key(&to)?;
                    if at != parents[1] {
                        return Ok(BTreeSet::new());
                    }
                    self.journal.check_parent(&at)?;
                    folders.insert(next.folder.clone(), (to, at));
                } else if !folders.contains_key(&next.folder) {
                    let opened =
                        self.open_destination(source, &root.pair, next.id)
                            .and_then(|open| match open {
                                true => descendant(&dir, &next.folder).map(Some),
                                false => Ok(None),
                            });
                    match opened {
                        Ok(Some(to)) => {
                            let at = directory_key(&to)?;
                            folders.insert(next.folder.clone(), (to, at));
                        }
                        Ok(None) => {
                            keep(self, &next, Reason::FolderRemoved);
                            refused.insert(next.folder);
                            continue;
                        }
                        Err(error) => {
                            keep(self, &next, failed(error));
                            continue;
                        }
                    }
                }
                let (_, at) = &folders[&next.folder];
                let (identity, subfolder) = if next.folder.as_os_str().is_empty() {
                    (scan.identity.to_vec(), None)
                } else {
                    let subfolder = Subfolder {
                        root: root.parent,
                        root_identity: scan.identity.to_vec(),
                        path: next.folder.clone(),
                    };
                    (subfolder.key_of(at.clone())?, Some(subfolder))
                };
                batch.push(Successor {
                    from: next.id,
                    directory: Directory {
                        parent: next.parent,
                        ..root.clone()
                    },
                    identity,
                    subfolder,
                    mapping: next.mapping.clone(),
                    file: next.file,
                    removed: false,
                    over: next.over,
                    joined: false,
                });
                files.insert(next.id, next);
            }
            self.keep_free_names(key, &mut batch)?;
            let free: BTreeSet<_> = batch.iter().map(|next| next.from).collect();
            for (_, next) in files.iter().filter(|(id, _)| !free.contains(id)) {
                keep(self, next, Reason::NameTaken);
            }
            for next in batch {
                self.running()?;
                let file = &files[&next.from];
                self.reads
                    .defer_move(root.account, &root.pair, file.file.identity, None);
                let old = file.path.parent().unwrap_or(Path::new(""));
                let name = file.path.file_name().and_then(|name| name.to_str());
                let name = name.ok_or_else(stale)?;
                let (to, at) = &folders[&file.folder];
                let open = if scan.parents.is_some() {
                    open_folder
                } else {
                    descendant
                };
                let unchanged = open(&dir, old).and_then(|from| {
                    let same = is_file(&from, name, file.file.identity)? == Some(file.stamp);
                    Ok(same.then_some(from))
                });
                if scan.parents.is_some() && !matches!(unchanged, Ok(Some(_))) {
                    return Ok(BTreeSet::new());
                }
                if !scheduled {
                    observe(Boundary::Moving)?;
                }
                if !current(file) {
                    continue;
                }
                if scheduled {
                    if let Some(from) = unchanged? {
                        let old_parent = self
                            .journal
                            .last_download(key, file.id)
                            .ok_or_else(stale)?
                            .directory
                            .parent;
                        let fresh = || {
                            current(file)
                                && !pending(old_parent)
                                && !source.catalog.ancestors(old_parent).any(pending)
                                && !source.catalog.ancestors(file.id).any(pending)
                                && !file
                                    .over
                                    .is_some_and(|id| source.catalog.ancestors(id).any(pending))
                        };
                        let parents = Parents {
                            keys: [directory_key(&from)?, at.clone()],
                            cached: scan.parents.is_some(),
                        };
                        if scan.parents.is_some_and(|keys| keys != &parents.keys) {
                            return Ok(BTreeSet::new());
                        }
                        if self.moving.is_none()
                            && self.scheduled_move(key, file, next, &parents, fresh, observe)?
                        {
                            // Reuse only a consecutive run between these same parents.
                            let reusable = |next: &Move| {
                                next.over.is_none()
                                    && next.folder == file.folder
                                    && next.path.parent() == file.path.parent()
                            };
                            if let Some(worker) = &self.moving
                                && file.over.is_none()
                                && ready.peek().is_some_and(reusable)
                            {
                                self.move_plan = Some(Box::new(MovePlan {
                                    root: root.clone(),
                                    identity: scan.identity.to_vec(),
                                    listing: Arc::downgrade(&source.catalog),
                                    revision: worker.revision,
                                    epoch: worker.epoch,
                                    cursor: self.runtime()?.0,
                                    waiting: Some(worker.attempt.clone()),
                                    parents: parents.keys,
                                    ready: ready.take(MOVES - 1).take_while(reusable).collect(),
                                }));
                            }
                            return Ok(BTreeSet::from([file.id]));
                        }
                        keep(
                            self,
                            file,
                            Reason::Failed("Waiting for a transfer to finish.".into()),
                        );
                    }
                    continue;
                }
                let attempt = || {
                    let Some(from) = unchanged? else {
                        return Ok(None);
                    };
                    let target = next.mapping.local.as_str();
                    let stamp = rename((&from, name), (to, target), file)?;
                    #[cfg(feature = "lab")]
                    if let Some(event) = MOVE.get() {
                        event(file.file.identity, MoveEvent::Returned);
                    }
                    if stamp.is_some() {
                        self.seen.moved(to, target)?;
                        changed.insert(from.metadata()?.ino(), from);
                        changed.insert(to.metadata()?.ino(), to.try_clone()?);
                    }
                    Ok(stamp)
                };
                match attempt() {
                    Ok(Some(stamp)) => {
                        digests.push(Digest {
                            scope: scan.scope.to_vec(),
                            inode: file.file.identity,
                            stamp,
                            content: file.file.content,
                        });
                        moved.push(next);
                    }
                    Ok(None) => (),
                    Err(error) => keep(self, file, failed(error)),
                }
            }
        }
        if moved.is_empty() {
            return Ok(BTreeSet::new());
        }
        for folder in changed.values() {
            folder.sync_all()?;
        }
        observe(Boundary::Moved)?;
        let ids = moved.iter().map(|next| next.from).collect();
        self.record_places(key, moved, &digests, observe)?;
        Ok(ids)
    }
}
// Temporary probe.
// Warm run 2.
// Temporary probe.
// Temporary probe.
