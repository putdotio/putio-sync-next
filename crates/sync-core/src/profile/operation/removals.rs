#[cfg(test)]
mod reserved;
#[cfg(test)]
pub(super) mod tests;

use super::super::journal::{RECORDS, scope};
use super::restore::Confirmation;
use super::{
    Boundary, Change, Directory, Download, Goal, Operation, Outcome, Profile, ReadFailure, Rescan,
    Retry, Source, Stage, Stream, Unpublished, fetch::open_file, move_exclusive, stale, unattended,
};
use crate::filenames;
use crate::folders::{
    Bindings, Catalog, Kept, Mode, OriginalSurvey, Pair, PlanItem, Poll, Reading, Seen, Settings,
    Stamp, Subfolder, Successor, Tally, create_folders, destination_parent, first_missing,
    is_waiting, nonce, root_was_missing, tally,
};
use crate::planner::{Action, Receipt};
use crate::profile::reads::{Digest, Purpose};
use rustix::fs::{AtFlags, statat};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// A settings change needs this file checked before it can continue.
#[derive(Debug)]
pub struct SettingsRead {
    directory: File,
    name: String,
    expected: (u64, u64, Stamp),
}

impl std::fmt::Display for SettingsRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sync is checking a local file before changing settings.")
    }
}

impl std::error::Error for SettingsRead {}

pub struct CheckedFile(Reading);

impl SettingsRead {
    pub(in crate::profile) fn needed(error: &io::Error) -> bool {
        error.get_ref().is_some_and(|e| e.is::<Self>())
    }

    pub fn check(self, cancelled: impl Fn() -> bool) -> io::Result<CheckedFile> {
        use std::os::unix::fs::MetadataExt;

        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let changed = || io::Error::other("A local file changed while Sync checked it.");
        let mut file = open_file(&self.directory, &self.name)?;
        let meta = file.metadata()?;
        let stamp = Stamp::of(&rustix::fs::fstat(&file)?).ok_or_else(changed)?;
        if (meta.dev(), meta.ino(), stamp) != self.expected {
            return Err(changed());
        }
        let read = Reading::of(&mut file, cancelled)?.ok_or_else(changed)?;
        if read.stamp != stamp || !read.describes(&self.directory, &self.name)? {
            return Err(changed());
        }
        Ok(CheckedFile(read))
    }
}

impl Profile {
    /// An interrupted update has at most a stage, backup and target. A preview can
    /// recheck only as many other arrivals as the cache can hold at once.
    pub fn settings_read_limit(&self) -> usize {
        3 * self.journal.pending_requests().count() + Seen::CAPACITY
    }

    pub fn checked_file(&self, file: CheckedFile) {
        self.seen.learn(file.0);
    }

    pub(in crate::profile) fn settings_receipt(
        &self,
        dir: &File,
        name: &str,
    ) -> io::Result<Option<Receipt>> {
        match self.seen.known(dir, name) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let Some(expected) = Seen::identity(dir, name)? else {
                    return Err(error);
                };
                let read = SettingsRead {
                    directory: dir.try_clone()?,
                    name: name.to_owned(),
                    expected,
                };
                Err(io::Error::new(io::ErrorKind::WouldBlock, read))
            }
            result => result,
        }
    }
}

/// How many staged files one step deletes. Each one syncs a folder and the journal.
const DELETIONS: usize = 4;
/// How many requests one survey drops. Each one syncs the journal.
const DROPS: usize = 4;

#[cfg(test)]
thread_local! {
    /// How many failed deletions this thread has reported.
    static REPORTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn report(op: &Operation, error: &io::Error) {
    #[cfg(test)]
    REPORTS.set(REPORTS.get() + 1);
    let path = op.local_path();
    eprintln!(
        "Cannot delete an unfinished download of {}: {error}",
        path.display()
    );
}

/// What to do next in one folder pair, in the order of the paths.
#[derive(Debug, Default)]
pub struct Survey {
    pub next: VecDeque<Next>,
    /// Some existing files have not been read yet. A later survey can find more.
    pub checking: bool,
    /// More requests no longer fit, and `next` leaves them out. Survey again at once.
    pub dropping: bool,
    /// The last removal by the user that this survey recorded. A later survey can find more.
    pub removed: Option<Operation>,
    /// Interrupted updates or cancellations that could not finish yet.
    pub stuck: Vec<(String, io::Error)>,
    /// Workers read the files of interrupted updates first. Survey again after each one.
    pub undoing: bool,
    /// Running downloads of versions that put.io no longer has.
    pub outdated: Vec<String>,
    /// Files moved, or more files have new IDs or new places than one survey records. Survey again.
    pub again: bool,
    /// What Sync leaves alone. Files that do not follow their place on put.io come first.
    pub kept: Vec<Kept>,
    /// `None` while interrupted updates come first.
    pub tally: Option<Tally>,
}

/// The interrupted updates of one folder pair.
#[derive(Default)]
struct Undone {
    changed: bool,
    /// Some updates wait for a worker that reads their files.
    reading: bool,
    /// The requests that no worker has yet.
    unread: Vec<String>,
    stuck: Vec<(String, io::Error)>,
}

/// Requests that no longer fit and are not dropped yet, with their paths.
#[derive(Default)]
struct Unfit {
    dropped: bool,
    /// Only the private stage is left. Other files can proceed while it is checked.
    cancelling: Vec<Operation>,
    running: BTreeMap<String, PathBuf>,
    left: BTreeMap<String, PathBuf>,
    // Unlike the batch limit, a pending change waits for a listing, not another survey.
    pending: BTreeSet<u64>,
    reserved: BTreeSet<PathBuf>,
}

pub(super) struct Listing<'a> {
    pub source: &'a Source,
    pub pending: &'a dyn Fn(u64) -> bool,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Next {
    Resume(String),
    Download(u64),
}

enum Destination {
    Ready,
    Held,
    Missing {
        dir: File,
        directory: Directory,
        folder: Subfolder,
        missing: PathBuf,
    },
}

impl Operation {
    pub(super) fn root(&self) -> (Directory, &[u8]) {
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
    /// Record new IDs and new places. Return the files that still wait, and whether any record
    /// changed, because another file or a move can depend on it.
    fn follow(
        &mut self,
        key: &[u8],
        next: Vec<Successor>,
        pending: &dyn Fn(u64) -> bool,
        observe: &mut impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<(BTreeSet<u64>, bool)> {
        let mut waiting: BTreeSet<_> = next.iter().map(|next| next.mapping.id).collect();
        if waiting.is_empty() || !self.journal.can_resume(key) {
            return Ok((waiting, false));
        }
        let mut batch = Vec::<Successor>::new();
        for next in next {
            if self.journal.is_pending(key, next.from)
                || self.journal.is_pending(key, next.mapping.id)
                || pending(next.from)
                || pending(next.mapping.id)
                || next.over.is_some_and(pending)
            {
                continue;
            }
            if batch.len() >= RECORDS && !next.joined {
                break;
            }
            batch.push(next);
        }
        let ids: BTreeSet<_> = batch
            .iter()
            .flat_map(|next| [next.from, next.mapping.id].into_iter().chain(next.over))
            .collect();
        let mut changed = false;
        let result = self.record_places(key, batch, &[], &mut |at| {
            observe(at)?;
            if ids.iter().copied().any(pending) {
                changed = true;
                return Err(stale());
            }
            Ok(())
        });
        if changed {
            return Ok((waiting, false));
        }
        let recorded = result?;
        waiting.retain(|id| !recorded.contains(id));
        Ok((waiting, !recorded.is_empty()))
    }

    /// Record these IDs and places together, and return the files that have them. A file whose name
    /// another record keeps is left out, because it would stop the whole folder pair.
    pub(super) fn record_places(
        &mut self,
        key: &[u8],
        mut batch: Vec<Successor>,
        digests: &[Digest],
        observe: &mut impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<BTreeSet<u64>> {
        for next in &mut batch {
            // The same survey can have recorded that deletion after its scan.
            next.over = next.over.filter(|&id| {
                let known = self.journal.last_download(key, id);
                known.is_some_and(|op| !op.is_removed())
            });
        }
        self.keep_free_names(key, &mut batch)?;
        let ids: BTreeSet<_> = batch.iter().map(|next| next.mapping.id).collect();
        if !ids.is_empty() {
            let ops = self.records(key, batch)?;
            self.journal.follow(ops, digests, observe)?;
        }
        Ok(ids)
    }

    /// The new records of these files. A name that a file takes from one that is gone is released
    /// first.
    pub(super) fn records(&self, key: &[u8], batch: Vec<Successor>) -> io::Result<Vec<Operation>> {
        let mut ops = Vec::new();
        for over in batch.iter().filter_map(|next| next.over) {
            let mut op = self.journal.last_download(key, over).ok_or_else(stale)?;
            let file = op.receipt().ok_or_else(stale)?;
            op.change = Change::Remove;
            op.outcome = Outcome::Removed(file);
            ops.push(self.record_of(op)?);
        }
        for next in batch {
            let mut op = self.journal.download(key, next.from)?.ok_or_else(stale)?;
            op.directory = next.directory;
            op.identity = next.identity;
            op.subfolder = next.subfolder;
            op.mapping = next.mapping;
            op.download = Some(Download::Rescan);
            op.change = Change::Rebind {
                from: next.from,
                previous: next.file,
            };
            if !next.removed {
                op.outcome = Outcome::Recovered(next.file);
            }
            ops.push(self.record_of(op)?);
        }
        Ok(ops)
    }

    /// A new record for a finished download, without what belongs to its request.
    fn record_of(&self, mut op: Operation) -> io::Result<Operation> {
        op.id = nonce()?;
        op.revision = self.revision;
        op.staging = None;
        op.streamed = false;
        op.unpublished = None;
        op.replaced_at = None;
        op.lost = 0;
        op.overtaken = false;
        Ok(op)
    }

    /// Leave out each file whose name another record keeps.
    pub(super) fn keep_free_names(&self, key: &[u8], batch: &mut Vec<Successor>) -> io::Result<()> {
        let mut folders = BTreeMap::new();
        let mut places = Vec::new();
        for next in &*batch {
            let to = scope(&next.directory, &next.identity)?;
            if !next.removed && !folders.contains_key(&to) {
                let saved = self
                    .journal
                    .baseline(next.directory.clone(), &next.identity)?;
                let names = saved.names.entries().iter();
                let names = names.map(|(&id, name)| (filenames::key(&name.local), id));
                folders.insert(to.clone(), names.collect::<BTreeMap<_, _>>());
            }
            let mut left = Vec::new();
            for id in [Some(next.from), next.over].into_iter().flatten() {
                let op = self.journal.last_download(key, id).ok_or_else(stale)?;
                left.push((scope(&op.directory, &op.identity)?, id));
            }
            places.push((to, filenames::key(&next.mapping.local), left));
        }
        loop {
            let left: BTreeSet<_> = places.iter().flat_map(|(.., left)| left).collect();
            let mut taken = BTreeSet::new();
            let free: Vec<_> = batch
                .iter()
                .zip(&places)
                .map(|(next, (to, name, _))| {
                    let kept = folders.get(to).and_then(|names| names.get(name));
                    let kept = kept.is_some_and(|&id| !left.contains(&(to.clone(), id)));
                    next.removed || (!kept && taken.insert((to, name)))
                })
                .collect();
            if free.iter().all(|free| *free) {
                return Ok(());
            }
            let mut keep = free.iter();
            batch.retain(|_| keep.next() == Some(&true));
            let mut keep = free.iter();
            places.retain(|_| keep.next() == Some(&true));
        }
    }

    pub fn check_download_destination(&self, account: u64, request: &str) -> io::Result<()> {
        let op = self.operation(account, request)?;
        self.journal.check_move(&op.directory, &op.identity)?;
        let settings = Self::saved_settings(&self.active, account)?;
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
                && self.journal.check_move(&op.directory, &op.identity).is_ok()
                && op.streamed
                && op.resumable_download()
                && op.outcome != Outcome::Intent
                && !self.running.contains(request)
                && self.journal.can_resume(&op.pair_key()?)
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
        if revision != self.revision {
            return Err(stale());
        }
        let source = read()?;
        let mut survey = self.survey(account, pair, &source, &read, &mut observe)?;
        if survey.undoing {
            let mut failed = None;
            for next in survey.next {
                if let Next::Resume(id) = next {
                    let op = self.operation(account, &id)?;
                    for mut file in self.unread_files(&op)? {
                        if let Some(reading) = Reading::of(&mut file, || false)? {
                            self.seen.learn(reading);
                        }
                    }
                    if !op.cancelling() {
                        failed = self.undo(op).err().or(failed);
                    }
                }
            }
            survey = self.survey(account, pair, &source, &read, &mut observe)?;
            if survey.undoing {
                return Err(failed.unwrap_or_else(stale));
            }
        }
        while survey.dropping {
            survey = self.survey(account, pair, &source, &read, &mut observe)?;
        }
        while self.clean_stages(account, &mut observe)? {}
        let mut last = survey.removed;
        for next in survey.next {
            let request = match next {
                Next::Resume(request) => request,
                Next::Download(id) => {
                    let request = self.request_download(&source, pair, id, &mut observe)?;
                    match request {
                        Some(request) => request,
                        None => continue,
                    }
                }
            };
            if let Some(write) = write.as_deref_mut() {
                self.stage_with(account, &request, now, &read, write, &mut observe)?;
            } else {
                self.advance(account, &request, Goal::Stage, now, &read, &mut observe)?;
            }
            self.advance(account, &request, Goal::Verify, now, &read, &mut observe)?;
            last = Some(self.advance(account, &request, Goal::Commit, now, &read, &mut observe)?);
        }
        match survey.stuck.into_iter().next() {
            Some((_, error)) => Err(error),
            None => Ok(last),
        }
    }

    /// Compare one download-only folder pair with put.io. Confirm files removed by the user, drop
    /// automatic downloads that no longer fit, and return what is left to download.
    pub fn survey(
        &mut self,
        account: u64,
        pair: &str,
        source: &Source,
        read: impl Fn() -> io::Result<Source>,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Survey> {
        self.survey_with_pending(account, pair, source, |_| false, read, observe)
    }

    /// Compare while notifications are arriving. A pending ID may no longer be
    /// in the catalog, but its unfinished download still belongs to this pair.
    pub fn survey_with_pending(
        &mut self,
        account: u64,
        pair: &str,
        source: &Source,
        pending: impl Fn(u64) -> bool,
        read: impl Fn() -> io::Result<Source>,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Survey> {
        let listing = Listing {
            source,
            pending: &pending,
        };
        self.survey_with(account, pair, listing, read, observe, None)?
            .ok_or_else(stale)
    }

    /// Continue a scheduled comparison, yielding while either directory walk is busy.
    pub fn scheduled_survey(
        &mut self,
        account: u64,
        pair: &str,
        source: &Source,
        pending: impl Fn(u64) -> bool,
        scan: &mut crate::folders::SurveyScan,
    ) -> io::Result<Option<Survey>> {
        scan.bind(&source.catalog, pair);
        let result = self.survey_with(
            account,
            pair,
            Listing {
                source,
                pending: &pending,
            },
            || Ok(source.clone()),
            |_| Ok(()),
            Some(scan),
        );
        if !matches!(result, Ok(None)) {
            *scan = Default::default();
        }
        result
    }

    fn survey_with(
        &mut self,
        account: u64,
        pair: &str,
        listing: Listing<'_>,
        read: impl Fn() -> io::Result<Source>,
        observe: impl FnMut(Boundary) -> io::Result<()>,
        scan: Option<&mut crate::folders::SurveyScan>,
    ) -> io::Result<Option<Survey>> {
        let mut survey = match self.compare(account, pair, listing, read, observe, scan) {
            Ok(None) => return Ok(None),
            Ok(Some(survey)) => Ok(survey),
            Err(error) => Err(error),
        };
        if !survey.as_ref().is_ok_and(|s| s.again || s.checking) {
            self.reads.end_sweep(account, pair);
        }
        if let Ok(survey) = &mut survey {
            let stuck = std::mem::take(&mut survey.stuck).into_iter();
            survey.stuck = stuck.map(|(id, error)| (id, unattended(error))).collect();
        }
        survey.map(Some).map_err(unattended)
    }

    fn survey_reads(
        &self,
        catalog: &Catalog,
        pair: &str,
        key: &[u8],
        scan: Poll,
    ) -> io::Result<Poll> {
        let purpose = if self.journal.can_resume(key) {
            Purpose::Sweep
        } else {
            self.reads.end_sweep(catalog.account(), pair);
            Purpose::Poll
        };
        self.schedule_reads(catalog, pair, scan, purpose)
    }

    fn compare(
        &mut self,
        account: u64,
        pair: &str,
        listing: Listing<'_>,
        read: impl Fn() -> io::Result<Source>,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
        mut background: Option<&mut crate::folders::SurveyScan>,
    ) -> io::Result<Option<Survey>> {
        self.running()?;
        let scheduled = background.is_some();
        let Listing { source, pending } = listing;
        let catalog = &source.catalog;
        if catalog.account() != account {
            return Err(stale());
        }
        if scheduled && self.unresolved_move(account, pair) {
            if self.moving.is_some() {
                return Ok(None);
            }
            self.verify_move(account, pair)?;
            return Ok(Some(Survey {
                again: true,
                ..Survey::default()
            }));
        }
        if scheduled && self.continue_moves(pair, &listing, &read, &mut observe)? {
            return Ok(Some(Survey {
                again: true,
                ..Survey::default()
            }));
        }
        let Some(mut scan) = self.poll_with(
            catalog,
            pair,
            None,
            (false, true),
            background.as_deref_mut(),
        )?
        else {
            return Ok(None);
        };
        #[cfg(test)]
        observe(Boundary::Compared)?;
        if scan.mode != Mode::Download {
            return Err(io::Error::other("Choose a download-only folder pair."));
        }
        let key = scope(&scan.baseline.directory, &scan.identity)?;
        // poll_with has checked the binding and generation, clearing any old
        // confirmation on invalidation. Never run the first poll's work twice.
        let original = background.as_deref_mut().and_then(|s| s.confirming.take());
        let (mut scan, mut stuck, confirmation) = if let Some(original) = original {
            if original.scan.scope != scan.scope
                || original.scan.baseline.directory != scan.baseline.directory
            {
                return Err(stale());
            }
            (
                original.scan,
                original.stuck,
                Confirmation::Checked(Box::new(scan)),
            )
        } else {
            let Undone {
                changed,
                reading,
                unread,
                stuck,
            } = self.undo_interrupted(&key)?;
            if reading {
                // A file of an interrupted update can be in private storage, so nothing else here can
                // tell what the user did.
                return Ok(Some(Survey {
                    next: unread.into_iter().map(Next::Resume).collect(),
                    undoing: true,
                    stuck,
                    ..Survey::default()
                }));
            }
            if changed {
                self.reads.end_sweep(account, pair);
                let Some(fresh) = self.poll_with(
                    catalog,
                    pair,
                    None,
                    (false, true),
                    background.as_deref_mut(),
                )?
                else {
                    return Ok(None);
                };
                scan = fresh;
            }
            let scan = self.survey_reads(catalog, pair, &key, scan)?;
            let confirmation = match background {
                None => Confirmation::Direct,
                Some(worker) if self.journal.can_resume(&key) && scan.needs_confirmation() => {
                    let Some(again) =
                        self.poll_with(catalog, pair, None, (false, true), Some(worker))?
                    else {
                        worker.confirming = Some(Box::new(OriginalSurvey { scan, stuck }));
                        return Ok(None);
                    };
                    Confirmation::Checked(Box::new(again))
                }
                Some(_) => Confirmation::Unneeded,
            };
            (scan, stuck, confirmation)
        };
        let checked_at = match confirmation {
            Confirmation::Checked(_) => Some(self.runtime()?.0),
            _ => None,
        };
        let renewed = self.journal.renewed(&key, catalog);
        let more = self.journal.mark(&key, &renewed)?;
        let mut successors = renewed.successors;
        let moving = successors.iter().map(|next| next.from).collect();
        let new = successors.iter().map(|next| next.mapping.id).collect();
        let unfit = self.drop_unfit(&key, &scan, catalog, &new, pending, &mut observe)?;
        let mut cleanup = VecDeque::new();
        for op in &unfit.cancelling {
            if self.running.contains(&op.id) {
                continue;
            }
            let id = op.id.clone();
            match self.unread_files(op) {
                Ok(files) if !files.is_empty() => cleanup.push_back(Next::Resume(id)),
                Err(error) => stuck.push((id, error)),
                Ok(_) => match self.finish_cancel(op.clone(), &read, &mut observe, Seen::known) {
                    Ok(_) => {
                        // Yield after one durable change and compare with the cancelled record.
                        return Ok(Some(Survey {
                            again: true,
                            stuck,
                            ..Survey::default()
                        }));
                    }
                    Err(error) => stuck.push((id, error)),
                },
            }
        }
        if !scheduled && !cleanup.is_empty() {
            // A direct rescan reads these files itself before continuing.
            return Ok(Some(Survey {
                undoing: true,
                next: cleanup,
                stuck,
                ..Survey::default()
            }));
        }
        self.running
            .leftovers
            .extend(self.journal.reclaimable(&key));
        successors.append(&mut scan.arrived);
        let (waiting, again) = self.follow(&key, successors, pending, &mut observe)?;
        self.end_restores(&key, &scan, catalog, &moving, pending)?;
        let gone = self.journal.gone(&key, catalog);
        scan.shared = self
            .journal
            .hold_shared(&key, catalog, &gone, &mut scan.items);
        // A predecessor or interrupted download may just have changed the
        // baseline. Get fresh evidence for that baseline on the next turn.
        let recheck = match checked_at {
            Some(cursor) => self.runtime()?.0 != cursor,
            None => false,
        };
        let removed = if recheck {
            None
        } else {
            self.record_removals(
                &key,
                (&scan, confirmation),
                &listing,
                &gone,
                &read,
                &mut observe,
            )?
        };
        let moved = self.move_files(&key, &mut scan, &listing, &read, &mut observe, scheduled)?;
        if scheduled && self.unresolved_move(account, pair) {
            return Ok(Some(Survey {
                again: true,
                ..Survey::default()
            }));
        }
        let mut kept = std::mem::take(&mut scan.moves.kept);
        let mut survey = Survey {
            again: recheck || again || more || !moved.is_empty() || unfit.dropped,
            outdated: unfit.running.keys().cloned().collect(),
            stuck,
            checking: scan.checking || scan.items.iter().any(|i| i.action == Action::Checking),
            dropping: !unfit.left.is_empty(),
            removed,
            ..Survey::default()
        };
        let ending = |item: &PlanItem| {
            let mut ending = unfit.running.values().chain(unfit.left.values());
            unfit.reserved.contains(&item.path) || ending.any(|path| *path == item.path)
        };
        let restorable: BTreeSet<_> = scan
            .restorable
            .iter()
            .filter_map(|item| item.remote)
            .collect();
        let mut offered = BTreeSet::new();
        for item in &mut scan.items {
            let Some(id) = item.remote else {
                continue;
            };
            if unfit
                .cancelling
                .iter()
                .any(|op| op.mapping.id == id || op.holds_cancelled_name(id, catalog))
            {
                // A replacement ID waits until the saved cancellation can
                // distinguish the same bytes from a new version.
                if item.action == Action::Download {
                    item.action = Action::Checking;
                }
                continue;
            }
            if waiting.contains(&id)
                || unfit.pending.contains(&id)
                || moved.contains(&id)
                || ending(item)
                || scan.moves.holds_back(item, catalog)
            {
                continue;
            }
            match self.journal.download(&key, id)? {
                Some(op)
                    if self.running.contains(&op.id)
                        || survey.stuck.iter().any(|(stuck, _)| *stuck == op.id) =>
                {
                    offered.insert(id);
                }
                Some(op) if unfit.left.contains_key(&op.id) => (),
                Some(mut op)
                    if op.resumable_download()
                        && !op.claimed()
                        && self.journal.can_resume(&key) =>
                {
                    offered.insert(id);
                    let now = self.now();
                    if op.retry.as_mut().is_some_and(|retry| retry.limit(now)) {
                        self.journal.save(&op, |_| Ok(()))?;
                    }
                    let refused = op.retry.filter(Retry::refused);
                    let waits = |retry: &Retry| retry.automatic_after().is_none_or(|at| at > now);
                    match refused.filter(waits) {
                        Some(retry) => {
                            let error = io::Error::other(op.advice(&retry));
                            survey.stuck.push((op.id, error));
                        }
                        None => survey.next.push_back(Next::Resume(op.id)),
                    }
                }
                _ if !self.journal.can_resume(&key) || self.journal.is_pending(&key, id) => (),
                previous if item.action == Action::Download && !restorable.contains(&id) => {
                    let Some(version) = catalog.version(id) else {
                        continue;
                    };
                    let allowed = || self.journal.can_download(&key, id, version, catalog, &gone);
                    let follows = |file: Receipt, parent| {
                        version != file.content.version
                            && scan.observed.holds(id, &file)
                            && catalog.lists(parent, id)
                            && allowed()
                    };
                    let eligible = match (scan.tracked.get(&id), previous) {
                        _ if self.journal.is_restoring(&key, id) => true,
                        (Some(own), Some(_)) => follows(own.file, own.directory.parent),
                        (_, None) => allowed(),
                        (None, Some(op)) => match op.outcome {
                            Outcome::Removed(file) => version != file.content.version && allowed(),
                            Outcome::Committed(file) | Outcome::Recovered(file)
                                if !scan.observed.holds(id, &file) =>
                            {
                                version != file.content.version && allowed()
                            }
                            Outcome::Committed(file) | Outcome::Recovered(file) => {
                                item.path == op.local_path() && follows(file, op.directory.parent)
                            }
                            _ => false,
                        },
                    };
                    if eligible {
                        offered.insert(id);
                        survey.next.push_back(Next::Download(id));
                    }
                }
                _ => (),
            }
        }
        survey.next.append(&mut cleanup);
        let settled = !(survey.again
            || survey.checking
            || survey.dropping
            || survey.removed.is_some()
            || !survey.outdated.is_empty());
        survey.tally = Some(tally(&scan, catalog, &offered, settled, &mut kept));
        survey.kept = kept;
        Ok(Some(survey))
    }

    /// How many bytes this download still needs.
    pub fn missing_bytes(&self, source: &Source, next: &Next) -> io::Result<u64> {
        let request = match next {
            Next::Download(id) => {
                let version = source.catalog.version(*id).ok_or_else(stale)?;
                return Ok(version.size);
            }
            Next::Resume(request) => request,
        };
        let op = self.operation(source.catalog.account(), request)?;
        if op.claimed() || op.cancelling() {
            return Ok(0);
        }
        Ok(op.content.size.saturating_sub(self.staged_bytes(&op)?))
    }

    /// Record one download that a survey found. `None` means that another survey must decide.
    pub fn request_download(
        &mut self,
        source: &Source,
        pair: &str,
        id: u64,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Option<String>> {
        self.running()?;
        if !self
            .open_destination(source, pair, id)
            .map_err(unattended)?
        {
            return Ok(None);
        }
        let request = nonce()?;
        self.prepare(source, pair, id, &request, Download::Rescan, observe)
            .map_err(unattended)?;
        Ok(Some(request))
    }

    /// Cancel a fresh download from the current survey without ever making it resumable.
    pub fn cancel_queued_download(
        &mut self,
        source: &Source,
        pair: &str,
        id: u64,
    ) -> io::Result<()> {
        self.running()?;
        let request = nonce()?;
        let op = match self
            .download_destination(source, pair, id)
            .map_err(unattended)?
        {
            Destination::Held => return Err(unattended(stale())),
            Destination::Ready => {
                let (mut op, _) = self
                    .planned_download(source, pair, id, &request, Download::Rescan)
                    .map_err(unattended)?;
                (op.lost, op.retry) = (0, None);
                op.outcome = Outcome::Cancelled;
                op
            }
            Destination::Missing {
                directory,
                folder,
                missing,
                ..
            } => {
                let catalog = &source.catalog;
                let settings = self.available_settings(catalog, pair)?;
                let history =
                    self.history(catalog, &directory, &folder.root_identity, Some(id), true)?;
                let directory = Directory {
                    parent: catalog.place(id).ok_or_else(stale)?.0,
                    ..directory
                };
                let (mapping, remote) =
                    settings.missing_download(catalog, &directory, id, self.revision, &history)?;
                let op = Operation {
                    id: request,
                    directory,
                    // An empty component cannot equal a serialized directory identity.
                    identity: folder.key_of(Vec::new())?,
                    download: Some(Download::Rescan),
                    staging: None,
                    streamed: false,
                    unpublished: None,
                    replaced_at: None,
                    lost: 0,
                    overtaken: false,
                    revision: self.revision,
                    baseline: 0,
                    local: super::generation(&[], &mapping.local, &Change::Create)?,
                    remote,
                    mapping,
                    content: catalog.version(id).ok_or_else(stale)?,
                    change: Change::Create,
                    outcome: Outcome::Cancelled,
                    upload: None,
                    retry: None,
                    subfolder: Some(folder.clone()),
                };
                let (root, dir) =
                    self.bindings
                        .open(&self.root, &settings, catalog.account(), pair)?;
                if root.key()? != folder.root_identity
                    || first_missing(&dir, &folder.path)? != Some(missing)
                {
                    return Err(unattended(stale()));
                }
                op
            }
        };
        self.check_download_overlap(&op)?;
        let key = (op.pair_key()?, id);
        self.journal.insert(&op)?;
        self.running.forget_attempts(&key);
        Ok(())
    }

    fn download_destination(
        &self,
        source: &Source,
        pair: &str,
        id: u64,
    ) -> io::Result<Destination> {
        let account = source.catalog.account();
        self.journal.check_pair(account, pair)?;
        let settings = Self::saved_settings(&self.active, account)?;
        let (root, dir) = self.bindings.open(&self.root, &settings, account, pair)?;
        let Pair { remote, mode, .. } = settings.pairs[pair];
        if mode != Mode::Download {
            return Err(stale());
        }
        let folder = source.catalog.folder_of(remote, id).ok_or_else(stale)?;
        let missing = first_missing(&dir, folder)?;
        if self.journal.has_moves() {
            let parent = missing.as_deref().and_then(Path::parent).unwrap_or(folder);
            let handle = crate::folders::descendant(&dir, parent)?;
            self.journal
                .check_parent(&crate::folders::directory_key(&handle)?)?;
        }
        let Some(missing) = missing else {
            return Ok(Destination::Ready);
        };
        let directory = Directory {
            account,
            pair: pair.into(),
            parent: remote,
            root_marker: root.marker.clone().ok_or_else(stale)?,
        };
        let key = scope(&directory, &root.key()?)?;
        if !self.journal.is_restoring(&key, id) && self.journal.held(&key, &missing) {
            return Ok(Destination::Held);
        }
        Ok(Destination::Missing {
            dir,
            directory,
            folder: Subfolder {
                root: remote,
                root_identity: root.key()?,
                path: folder.to_owned(),
            },
            missing,
        })
    }

    /// Create the folder of a new download. A missing folder that held downloads before was removed
    /// by the user and stays removed, unless the user wants this file back.
    pub(super) fn open_destination(
        &self,
        source: &Source,
        pair: &str,
        id: u64,
    ) -> io::Result<bool> {
        let (dir, directory, folder) = match self.download_destination(source, pair, id)? {
            Destination::Ready => return Ok(true),
            Destination::Held => return Ok(false),
            Destination::Missing {
                dir,
                directory,
                folder,
                ..
            } => (dir, directory, folder),
        };
        let remote = folder.root;
        let above: BTreeMap<_, _> = source.catalog.folders_above(remote, id).collect();
        let above: BTreeMap<_, _> = above.into_iter().map(|(id, path)| (path, id)).collect();
        create_folders(&dir, &folder.path, |path, new| {
            let subfolder = Subfolder {
                root: remote,
                root_identity: folder.root_identity.clone(),
                path: path.to_owned(),
            };
            let directory = Directory {
                parent: *above.get(path).ok_or_else(stale)?,
                ..directory.clone()
            };
            let known = self.journal.baseline(directory, &subfolder.key(new)?)?;
            Ok(!known.files.is_empty())
        })?;
        Ok(true)
    }

    /// Drop some requests that no longer fit, or that got the name of an overwritten file. A
    /// running one ends only for a new version or an exclude rule. Every other mismatch can pass
    /// before its last byte, and the end checks again.
    fn drop_unfit(
        &mut self,
        key: &[u8],
        scan: &Poll,
        catalog: &Catalog,
        renewed: &BTreeSet<u64>,
        pending_change: &dyn Fn(u64) -> bool,
        observe: &mut impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Unfit> {
        let (mut dropped, mut unfit) = (0, Unfit::default());
        let pending: Vec<_> = self.journal.pending_in(key).cloned().collect();
        for id in pending {
            let op = self.journal.get(&id)?.ok_or_else(stale)?;
            if op.cancelling() {
                unfit.cancelling.push(op);
                continue;
            }
            let renewed = renewed.contains(&op.mapping.id);
            let current = catalog.version(op.mapping.id) == Some(op.content) && !renewed;
            let folder = op.subfolder.as_ref();
            let root = folder.map_or(op.directory.parent, |folder| folder.root);
            let excluded = catalog.folder_of(root, op.mapping.id).is_some()
                && !scan.files.contains(&op.mapping.id);
            let running = self.running.contains(&id);
            let cancel = running && (!current || excluded);
            let discard = !running
                && op.resumable_download()
                && !op.claimed()
                && (renewed || !self.fits(&op, scan, catalog)?);
            if !cancel && !discard {
                continue;
            }
            let lost = discard
                && dropped < DROPS
                && op.outcome != Outcome::Intent
                && !self.stage_fits(&op);
            if pending_change(op.mapping.id) || pending_change(op.directory.parent) {
                unfit.pending.insert(op.mapping.id);
                unfit.reserved.insert(op.local_path());
            } else if running {
                unfit.running.insert(id, op.local_path());
            } else {
                if dropped == DROPS {
                    unfit.left.insert(id, op.local_path());
                    continue;
                }
                self.keep_attempts(&op, lost)?;
                self.drop_download(op, &mut *observe)?;
                dropped += 1;
                unfit.dropped = true;
            }
        }
        Ok(unfit)
    }

    fn fits(&self, op: &Operation, scan: &Poll, catalog: &Catalog) -> io::Result<bool> {
        let id = op.mapping.id;
        if !self.stage_fits(op) {
            return Ok(false);
        }
        if catalog.version(id) != Some(op.content)
            || !catalog.matches_file(id, op.directory.parent, &op.mapping.remote)
        {
            return Ok(false);
        }
        let planned = scan.items.iter().any(|item| {
            item.remote == Some(id)
                && item.path == op.local_path()
                && matches!(item.action, Action::Download | Action::Checking)
        });
        if !planned {
            return Ok(false);
        }
        let settings = Self::saved_settings(&self.active, op.directory.account)?;
        match op.destination(&self.root, &self.bindings, &settings) {
            Err(error) if is_waiting(&error) => Err(error),
            Err(error) if error.raw_os_error().is_none() => Ok(root_was_missing(&error)),
            _ => Ok(true),
        }
    }

    /// Whether the staged file can still become the download. It is never read here, and a drive
    /// or private folder out of reach proves nothing.
    fn stage_fits(&self, op: &Operation) -> bool {
        let Ok(found) = self.find_stage(op) else {
            return true;
        };
        let Some((folder, entry)) = found else {
            return false;
        };
        let Some(entry) = entry else {
            return op.outcome == Outcome::Intent;
        };
        let Some(stamp) = Stamp::of(&entry) else {
            return false;
        };
        match (op.outcome, op.receipt()) {
            (Outcome::Allocated(identity), _) => {
                entry.st_ino == identity && stamp.size <= op.content.size
            }
            (_, Some(file)) => {
                let changed = |reading: Reading| reading.receipt() != file;
                let reading = self.seen.reading(&folder, &op.stage());
                entry.st_ino == file.identity
                    && stamp.size == op.content.size
                    && !reading.is_ok_and(|reading| reading.is_some_and(changed))
            }
            _ => false,
        }
    }

    /// Let the next request for the same file continue with the attempts and the wait of this one.
    fn keep_attempts(&mut self, op: &Operation, lost: bool) -> io::Result<()> {
        let attempts = if lost {
            let lost = (op.lost + 1).min(Retry::LIMIT);
            let wait = Retry::wait(lost, self.now(), ReadFailure::Lost)?;
            (lost, Some(wait))
        } else {
            (op.lost, op.retry)
        };
        let file = (op.pair_key()?, op.mapping.id);
        self.running.keep_attempts(file, op.content, attempts);
        Ok(())
    }

    fn drop_download(
        &mut self,
        mut op: Operation,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<()> {
        if op.outcome == Outcome::Intent
            && !matches!(self.find_stage(&op), Ok(None | Some((_, None))))
        {
            op.unpublished = Some(Unpublished::Empty);
        }
        op.outcome = Outcome::Dropped;
        (op.lost, op.retry) = (0, None);
        self.journal.finish(&op, None, observe)?;
        if op.retained() {
            self.cleaning.enqueue(op.id);
        }
        Ok(())
    }

    /// Take one short step towards deleting the staged files of dropped requests that never had a
    /// name in their folder pair. Return whether more are left. A file that cannot be deleted now
    /// waits for the next survey.
    pub fn clean_stages(
        &mut self,
        account: u64,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<bool> {
        if self.runtime()?.1 {
            return Ok(false);
        }
        for _ in 0..DELETIONS {
            let Some(request) = self.running.leftovers.pop_first() else {
                self.clear_left()?;
                return Ok(false);
            };
            let mut op = self.journal.get(&request)?.ok_or_else(stale)?;
            if op.directory.account != account || self.running.contains(&request) {
                continue;
            }
            observe(Boundary::CleanupPending)?;
            if let Err(error) = self.delete_unpublished(&op) {
                if self.private_folder(&op).is_ok() && self.running.reported.insert(request) {
                    report(&op, &error);
                }
                continue;
            }
            observe(Boundary::Cleaned)?;
            op.unpublished = None;
            self.journal.finish(&op, None, &mut observe)?;
        }
        Ok(!self.running.leftovers.is_empty())
    }

    /// Give the waiting downloads of one folder pair new attempts.
    pub fn retry_downloads(&mut self, account: u64, pair: &str) -> io::Result<()> {
        self.running()?;
        let settings = Self::saved_settings(&self.active, account)?;
        if !settings.pairs.contains_key(pair) {
            return Err(io::Error::other("Choose a configured folder pair."));
        }
        self.running.forget_all_attempts();
        self.reads.end_sweep(account, pair);
        let requests: Vec<_> = self.journal.pending_requests().cloned().collect();
        for request in requests {
            let op = self.journal.get(&request)?.ok_or_else(stale)?;
            if op.directory.account == account && op.directory.pair == pair {
                self.renew_attempts(op)?;
            }
        }
        Ok(())
    }

    /// Give one waiting download new attempts.
    pub(super) fn renew_attempts(&mut self, mut op: Operation) -> io::Result<()> {
        if op.resumable_download()
            && (op.lost > 0 || op.retry.is_some())
            && !self.running.contains(&op.id)
        {
            (op.lost, op.retry) = (0, None);
            self.journal.save(&op, |_| Ok(()))?;
        }
        Ok(())
    }

    /// Drop automatic downloads of folder pairs that are no longer configured.
    pub fn drop_orphans(&mut self, account: u64) -> io::Result<()> {
        let settings = Self::saved_settings(&self.active, account)?;
        let requests: Vec<_> = self.journal.pending_requests().cloned().collect();
        for request in requests {
            let op = self.journal.get(&request)?.ok_or_else(stale)?;
            if op.directory.account != account
                || self
                    .journal
                    .check_move(&op.directory, &op.identity)
                    .is_err()
                || !op.resumable_download()
                || self.running.contains(&request)
            {
                continue;
            }
            let (path, claimed) = (op.local_path(), op.claimed());
            if claimed {
                match self.waits_for_reads(&op) {
                    Ok(true) => continue,
                    Err(error) => {
                        eprintln!("Cannot check {}: {error}", path.display());
                        continue;
                    }
                    Ok(false) => (),
                }
            }
            if claimed && let Err(error) = self.running().and_then(|()| self.undo(op)) {
                if SettingsRead::needed(&error) {
                    return Err(error);
                }
                eprintln!("Cannot undo the update of {}: {error}", path.display());
                continue;
            }
            let op = self.journal.get(&request)?.ok_or_else(stale)?;
            if op.resumable_download() && self.bound(&op, &settings)? != Some(Mode::Download) {
                self.drop_download(op, |_| Ok(()))?;
            }
        }
        self.running
            .leftovers
            .extend(self.journal.all_reclaimable());
        Ok(())
    }

    /// Undo interrupted updates while their folder pair is still configured. This moves the user's
    /// own files back, so it also works while Sync is stopped. Fail while the folder of a pair that
    /// `leaves` waits to open.
    pub(in crate::profile) fn return_files(
        &mut self,
        leaves: impl Fn(&Directory) -> bool,
    ) -> io::Result<()> {
        let requests: Vec<_> = self.journal.pending_requests().cloned().collect();
        for request in requests {
            let op = self.journal.get(&request)?.ok_or_else(stale)?;
            if op.resumable_download() && op.claimed() {
                let (path, edited) = (op.local_path(), self.holds_backup(&op));
                let directory = op.directory.clone();
                if edited && let Err(error) = self.return_backup(&op) {
                    eprintln!("Cannot return {}: {error}", path.display());
                }
                if let Err(error) = self.end(op, true) {
                    if SettingsRead::needed(&error) {
                        return Err(error);
                    }
                    // Without its pair, nothing would return this file later.
                    if edited && is_waiting(&error) && leaves(&directory) {
                        return Err(error);
                    }
                    eprintln!("Cannot undo the update of {}: {error}", path.display());
                }
            }
        }
        Ok(())
    }

    /// What was read of an arrived file, so that no later scan has to read it again.
    pub(super) fn digest(
        &self,
        op: &Operation,
        dir: &File,
        file: Receipt,
    ) -> io::Result<Option<Digest>> {
        let Some(reading) = self.seen.reading(dir, &op.mapping.local)? else {
            return Ok(None);
        };
        Ok(Some(Digest {
            scope: op.root().1.to_vec(),
            inode: file.identity,
            stamp: reading.stamp,
            content: reading.content,
        }))
    }

    /// Finish an interrupted update whose files are all in their final places.
    fn record_arrived(&mut self, op: &Operation, dir: &File) -> io::Result<bool> {
        if !self.left_stage(op) {
            return Ok(false);
        }
        let Some(scratch) = self.cancellation_scratch(op)? else {
            return Ok(false);
        };
        let file = op.receipt().ok_or_else(stale)?;
        let kept = self.settings_receipt(&scratch, &op.backup())?;
        if self.settings_receipt(dir, &op.mapping.local)? != Some(file)
            || kept.is_some_and(|kept| op.change != Change::Replace(kept))
        {
            return Ok(false);
        }
        let baseline = self.journal.baseline(op.directory.clone(), &op.identity)?;
        if op.check_baseline(&baseline).is_err() {
            return Ok(false);
        }
        // The crash can have come before the move was safe on the drive.
        dir.sync_all()?;
        scratch.sync_all()?;
        let mut op = op.clone();
        op.baseline = baseline.revision;
        op.outcome = Outcome::Recovered(file);
        (op.lost, op.retry) = (0, None);
        let digest = self.digest(&op, dir, file)?;
        self.journal.commit(&op, baseline, digest, |_| Ok(()))?;
        Ok(true)
    }

    /// How the folder pair of a request works now, as long as it still has the same folders.
    fn bound(&self, op: &Operation, settings: &Settings) -> io::Result<Option<Mode>> {
        let (directory, identity) = op.root();
        let pair = settings.pairs.get(&directory.pair);
        let pair = pair.filter(|pair| pair.remote == directory.parent);
        let root = self.bindings.root(directory.account, &directory.pair);
        let (Some(pair), Some(root)) = (pair, root) else {
            return Ok(None);
        };
        Ok((root.key()? == identity).then_some(pair.mode))
    }

    /// The files that an undo compares and nobody has read since the start. A worker reads them.
    /// Check every readable file before reporting one that cannot be opened.
    pub(super) fn unread_files(&self, op: &Operation) -> io::Result<Vec<File>> {
        if op.cancelling() {
            // A streamed prefix has no receipt and stays private. Only read a
            // complete stage or a synthetic prefix that cleanup must verify.
            if (op.receipt().is_some() || !op.streamed)
                && let Some(dir) = self.cancellation_scratch(op)?
                && self.seen.unread(&dir, &op.stage())?
            {
                let stage = open_file(&dir, &op.stage())?;
                op.check_cancel_stage(&dir, &rustix::fs::fstat(&stage)?)?;
                return Ok(vec![stage]);
            }
            return Ok(Vec::new());
        }
        let mut failed = None;
        let mut find = || -> io::Result<Vec<File>> {
            let settings = Self::saved_settings(&self.active, op.directory.account)?;
            if self.bound(op, &settings)? != Some(Mode::Download) {
                return Ok(Vec::new());
            }
            let dir = op.destination(&self.root, &self.bindings, &settings)?;
            let Some(scratch) = self.cancellation_scratch(op)? else {
                return Ok(Vec::new());
            };
            let mut files = Vec::new();
            for (dir, name, target) in [
                (&scratch, &op.stage(), false),
                (&scratch, &op.backup(), false),
                (&dir, &op.mapping.local, true),
            ] {
                if self.seen.unread(dir, name)? {
                    match open_file(dir, name) {
                        Ok(file) => files.push(file),
                        // Before either move, the target helps republish but cannot block undo.
                        Err(_) if target && !self.left_stage(op) && !self.holds_backup(op) => (),
                        Err(error) => failed = Some(error),
                    }
                }
            }
            Ok(files)
        };
        let files = find().unwrap_or_default();
        match failed {
            Some(error) if files.is_empty() => Err(error),
            _ => Ok(files),
        }
    }

    /// Whether a worker must read files before an undo. The user's own file does not wait for
    /// that, because the worker can wait for put.io.
    fn waits_for_reads(&self, op: &Operation) -> io::Result<bool> {
        if let Err(error) = self.running().and_then(|()| self.return_backup(op)) {
            eprintln!("Cannot return {}: {error}", op.local_path().display());
        }
        Ok(!self.unread_files(op)?.is_empty())
    }

    /// Move the previous version back when no file has its name.
    fn return_backup(&self, op: &Operation) -> io::Result<()> {
        let settings = Self::saved_settings(&self.active, op.directory.account)?;
        if !matches!(op.change, Change::Replace(_))
            || self.bound(op, &settings)? != Some(Mode::Download)
        {
            return Ok(());
        }
        let (root, identity) = op.root();
        self.bindings
            .recovery_root(&self.root, &settings, &root, identity)?;
        let dir = op.destination(&self.root, &self.bindings, &settings)?;
        let Some(scratch) = self.cancellation_scratch(op)? else {
            return Ok(());
        };
        let (backup, target) = (op.backup(), &op.mapping.local);
        let absent = |dir: &File, name: &str| {
            let entry = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW);
            matches!(entry, Err(rustix::io::Errno::NOENT))
        };
        if absent(&dir, target) && !absent(&scratch, &backup) {
            self.move_back(&scratch, op, &dir)?;
        }
        Ok(())
    }

    fn move_back(&self, scratch: &File, op: &Operation, dir: &File) -> io::Result<()> {
        move_exclusive(scratch, &op.backup(), dir, &op.mapping.local)?;
        self.seen.moved(dir, &op.mapping.local)
    }

    /// Undo the interrupted updates of a folder pair, unless their files must be read first.
    fn undo_interrupted(&mut self, key: &[u8]) -> io::Result<Undone> {
        let mut found = Undone::default();
        let pending: Vec<_> = self.journal.pending_in(key).cloned().collect();
        for id in pending {
            let op = self.journal.get(&id)?.ok_or_else(stale)?;
            if op.resumable_download() && op.claimed() {
                if self.running.contains(&id) {
                    found.reading = true;
                    continue;
                }
                match self.waits_for_reads(&op) {
                    Ok(true) => {
                        found.reading = true;
                        found.unread.push(id);
                        continue;
                    }
                    Err(error) => {
                        found.stuck.push((id, error));
                        continue;
                    }
                    Ok(false) => (),
                }
                match self.undo(op) {
                    Ok(()) => found.changed = true,
                    Err(error) => found.stuck.push((id, error)),
                }
            }
        }
        Ok(found)
    }

    /// End an interrupted update without asking put.io. A new file that is in its place stays there
    /// and is recorded. Otherwise the request can publish its file again, or ends when the user
    /// changed the file in the meantime.
    pub(super) fn undo(&mut self, op: Operation) -> io::Result<()> {
        self.end(op, false)
    }

    /// Before its settings change, an edit of the previous version returns to its name.
    fn end(&mut self, mut op: Operation, leaving: bool) -> io::Result<()> {
        let settings = Self::saved_settings(&self.active, op.directory.account)?;
        if self.bound(&op, &settings)?.is_none() {
            if self.holds_backup(&op) {
                eprintln!(
                    "The previous version of {} can be {} in {}.",
                    op.local_path().display(),
                    op.backup(),
                    op.private_place()
                );
            }
            return self.drop_download(op, |_| Ok(()));
        }
        let (root, identity) = op.root();
        let present = |profile: &Self| {
            let bindings = &profile.bindings;
            bindings.recovery_root(&profile.root, &settings, &root, identity)
        };
        present(self)?;
        let ready = match op.destination(&self.root, &self.bindings, &settings) {
            Ok(dir) if self.record_arrived(&op, &dir)? => return Ok(()),
            Ok(dir) => self.put_back(&op, &dir, leaving)?,
            Err(error) if folder_changed(&error) => {
                if self.holds_backup(&op) {
                    return Err(io::Error::other(format!(
                        "The folder of {} changed during an update. Put the original folder back, so that Sync can return the file.",
                        op.local_path().display()
                    )));
                }
                false
            }
            Err(error) => return Err(error),
        };
        if !ready {
            // Something is missing. The drive can have disappeared in the meantime.
            present(self)?;
            self.keep_attempts(&op, true)?;
            if self.left_stage(&op) {
                self.journal
                    .end_restores(&op.pair_key()?, &[op.mapping.id])?;
            }
            return self.drop_download(op, |_| Ok(()));
        }
        op.outcome = Outcome::Verified(op.receipt().ok_or_else(stale)?);
        op.retry = None;
        self.journal.save(&op, |_| Ok(()))
    }

    /// Whether the new file already left private storage. Then the user saw it in the folder.
    fn left_stage(&self, op: &Operation) -> bool {
        match self.cancellation_scratch(op) {
            Ok(Some(scratch)) => {
                let entry = statat(scratch, op.stage(), AtFlags::SYMLINK_NOFOLLOW);
                matches!(entry, Err(rustix::io::Errno::NOENT))
            }
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// Whether the only copy of the previous version can be in private storage.
    fn holds_backup(&self, op: &Operation) -> bool {
        let absent = |scratch| {
            let entry = statat(scratch, op.backup(), AtFlags::SYMLINK_NOFOLLOW);
            matches!(entry, Err(rustix::io::Errno::NOENT))
        };
        matches!(op.change, Change::Replace(_)) && !self.scratch(op).is_ok_and(absent)
    }

    /// Return whether the downloaded file is staged again. A program that still has one of the
    /// files open can change it in private storage, so both can hold an edit.
    fn put_back(&self, op: &Operation, dir: &File, leaving: bool) -> io::Result<bool> {
        let Some(scratch) = self.cancellation_scratch(op)? else {
            return Ok(false);
        };
        let (stage, backup, target) = (op.stage(), op.backup(), &op.mapping.local);
        let file = op.receipt();
        let old = match op.change {
            Change::Replace(old) => Some(old),
            _ => None,
        };
        let edited = |name: &str| {
            io::Error::other(format!(
                "{} changed during an update. Your copy is {name} in {}. Move it to a safe place, so that Sync can continue.",
                op.local_path().display(),
                op.private_place()
            ))
        };
        let saved = match old {
            Some(_) => self.settings_receipt(&scratch, &backup)?,
            None => None,
        };
        let mut staged = self.settings_receipt(&scratch, &stage)?;
        if staged.is_some() && staged != file {
            return Err(edited(&stage));
        }
        if leaving
            && staged.is_none()
            && saved.is_some()
            && self.settings_receipt(dir, target)? == file
        {
            move_exclusive(dir, target, &scratch, &stage)?;
            let moved = self
                .seen
                .moved(&scratch, &stage)
                .and_then(|()| self.seen.known(&scratch, &stage));
            if moved.as_ref().is_ok_and(|found| *found == file) {
                staged = file;
            } else {
                move_exclusive(&scratch, &stage, dir, target)?;
                moved?;
            }
        }
        if saved.is_some() {
            if self.settings_receipt(dir, target)?.is_none() {
                self.move_back(&scratch, op, dir)?;
            } else if saved != old {
                return Err(edited(&backup));
            }
        }
        Ok(staged == file)
    }
}

/// The folder of a file was moved or deleted, and another one may have its name.
fn folder_changed(error: &io::Error) -> bool {
    use rustix::io::Errno;
    if is_waiting(error) {
        return false;
    }
    let code = error.raw_os_error();
    code.is_none_or(|code| {
        [Errno::NOTDIR, Errno::LOOP]
            .map(Errno::raw_os_error)
            .contains(&code)
    })
}
