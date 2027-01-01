//! Downloads of the normal daemon. The main loop owns the profile and takes one short step at a
//! time. Workers fetch and check bytes, and write only private staged files.

use super::auth::{Events, Hint, Hints, Owner, Route, is_gone, too_large};
use super::folders::path;
use super::pace::Pace;
use super::problems::{
    denied, explain, large_here, large_on_putio, missing_folder, problem, read_only, trouble,
};
use super::{Inbox, attend};
use crate::timeline::{FullReason, Point};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};
use sync_client::{ActivityFile, ActivityState, Problem, Reason};
use sync_core::folders::{
    self, Tally, closed_folder, destination_was_missing, is_waiting, local_excess, root_was_missing,
};
use sync_core::profile::{Boundary, Fetched, Goal, Next, Outcome, Profile, Source, Started};
use tokio::runtime::Runtime;
use tokio::sync::watch;
use tokio::task::{Id, JoinError, JoinSet};

const LONGEST: Duration = Duration::from_secs(900);
/// A check forgets this wait.
const WEEK: Duration = Duration::from_secs(7 * 24 * 3600);
const SHORT: Duration = Duration::from_secs(60);
/// The highest limit that the settings accept.
const FULL: u32 = 1_048_576;
const ACTIVITY_LIMIT: usize = 20;

/// When the service downloads.
#[derive(Clone, Copy, Debug)]
pub struct Schedule {
    /// The most files to download at the same time.
    pub at_once: usize,
    /// How often to compare local files and, without notifications, list put.io.
    pub every: Duration,
    /// How to hear of changes before that. `None` only looks on schedule.
    pub events: Option<Events>,
}

impl Schedule {
    /// What the shipped program uses.
    pub const SHIPPED: Self = Self {
        at_once: 4,
        every: Duration::from_secs(900),
        events: Some(Events::SHIPPED),
    };
}

/// Wait longer after each failure in a row.
#[derive(Default)]
pub(super) struct Backoff {
    pub failures: u32,
    pub until: Option<Instant>,
    /// Why it waits.
    pub reason: Option<Problem>,
    /// The folder pair is above its limit.
    pub too_large: bool,
}

impl Backoff {
    /// Failures during a wait belong to the same problem.
    fn fail(&mut self, longest: Duration) {
        if self.waits() {
            return;
        }
        let wait = Duration::from_secs(1 << self.failures.min(16)).min(longest);
        self.failures += 1;
        self.until = Some(Instant::now() + wait);
    }

    /// Try again now. The reason stays until the file arrives or fails again.
    fn end(&mut self) {
        (self.failures, self.until) = (0, None);
    }

    pub(super) fn waits(&self) -> bool {
        self.until.is_some_and(|at| at > Instant::now())
    }

    /// When to take the next step. A failed one, for example without the database, comes again.
    pub fn after(&mut self, step: io::Result<Option<Duration>>) -> Option<Duration> {
        let error = match step {
            Ok(wait) => {
                *self = Self::default();
                return wait;
            }
            Err(error) => error,
        };
        if !self.waits() {
            eprintln!("Cannot schedule downloads: {error}");
            self.fail(SHORT);
        }
        self.until.map(remaining)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Plan {
    NeedsListing,
    NeedsComparison,
    Ready,
}

pub(super) struct Pair {
    queue_id: Option<u64>,
    settings: folders::Pair,
    pace: Pace,
    source: Option<Source>,
    /// A failed comparison cannot replace the ancestry of unfinished downloads.
    compared: Option<Arc<folders::Catalog>>,
    /// Missing items the last survey checked, including workers awaiting cancellation.
    deferred: BTreeMap<u64, Vec<u64>>,
    /// Where the put.io folder was at the last check.
    place: Option<PathBuf>,
    check: Instant,
    on_long_interval: bool,
    local: Instant,
    hint: Hint,
    pub checks: Backoff,
    /// Compare the folders again at this time.
    survey: Option<Instant>,
    scan: folders::SurveyScan,
    pub surveys: Backoff,
    /// Survey again once every existing file has been read.
    pub reading: bool,
    /// Survey again after each finished file, because interrupted updates come first.
    undoing: bool,
    plan: Plan,
    next: VecDeque<Next>,
    pub later: BTreeMap<Next, Backoff>,
    /// Files that wait for the user, and why.
    pub held: BTreeMap<Next, Problem>,
    /// Files that a later survey offers again.
    pub aside: BTreeSet<Next>,
    /// The drive has no space for files that miss this many bytes.
    full: Option<u64>,
    pub space: Backoff,
    /// Where every file stood in the last survey. A finished download leaves it.
    pub tally: Option<Tally>,
    /// What the last survey left alone.
    pub skipped: Vec<Problem>,
}

impl Pair {
    fn new(settings: folders::Pair) -> Self {
        let now = Instant::now();
        Self {
            queue_id: None,
            settings,
            pace: Pace::new(FULL),
            source: None,
            compared: None,
            deferred: BTreeMap::new(),
            place: None,
            check: now,
            on_long_interval: false,
            local: now,
            hint: Hint::new(now),
            checks: Backoff::default(),
            survey: None,
            scan: Default::default(),
            surveys: Backoff::default(),
            reading: false,
            undoing: false,
            plan: Plan::NeedsListing,
            next: VecDeque::new(),
            later: BTreeMap::new(),
            held: BTreeMap::new(),
            aside: BTreeSet::new(),
            full: None,
            space: Backoff::default(),
            tally: None,
            skipped: Vec::new(),
        }
    }

    /// Whether both settings name the same two folders.
    fn connects(&self, other: &folders::Pair) -> bool {
        self.settings.local == other.local && self.settings.remote == other.remote
    }

    fn wanted_check(&self) -> Instant {
        let at = self.hint.at().map_or(self.check, |at| at.min(self.check));
        self.checks.until.map_or(at, |until| until.max(at))
    }

    pub fn next_local(&self) -> Option<Instant> {
        let at = self
            .surveys
            .until
            .map_or(self.local, |at| at.max(self.local));
        (self.checks.failures == 0 && at < self.check).then_some(at)
    }

    pub fn next_full(&self, quiet: Instant) -> Instant {
        if self.hint.parents.is_some() && self.checks.failures == 0 {
            self.check.max(quiet)
        } else {
            self.next_check(quiet)
        }
    }

    fn compare(&mut self, now: Instant, every: Duration) {
        self.local = now + every;
        self.later.values_mut().for_each(Backoff::end);
        self.survey = Some(now);
    }

    fn schedule(&mut self, now: Instant, every: Duration, connected: bool) {
        if !connected {
            self.on_long_interval = false;
            self.check = self.check.min(self.local);
        }
        if self.check <= now {
            self.local = self.check;
        }
        if self.next_local().is_some_and(|at| at <= now) {
            self.compare(now, every);
        }
    }

    fn checked(&mut self, start: Instant, now: Instant, schedule: Schedule, connected: bool) {
        self.plan = Plan::NeedsComparison;
        self.checks = Backoff::default();
        let scheduled = self.check <= start;
        let opening = !self.on_long_interval && self.hint.parents.is_none();
        let gap = schedule.events.map_or(LONGEST, |events| events.gap);
        self.hint.checked(now, now - start, gap);
        if scheduled {
            self.compare(now, schedule.every);
            self.check = self.local;
        } else if self.surveys.until.is_none() {
            self.survey = Some(now);
        }
        if connected && (scheduled || opening) {
            self.on_long_interval = true;
            self.check = now + schedule.every * 8;
        }
    }

    pub fn next_check(&self, quiet: Instant) -> Instant {
        let at = self.wanted_check();
        let first = self.source.is_none() && self.checks.failures == 0;
        if first { at } else { at.max(quiet) }
    }

    fn fresh(&self) -> bool {
        self.plan != Plan::NeedsListing
    }

    fn current_plan(&self) -> bool {
        self.plan == Plan::Ready
    }

    fn affected(&self, file: u64, hints: Option<&Hints>) -> bool {
        let Some(source) = &self.source else {
            return true;
        };
        let relevant = |id| {
            id == file
                || source.catalog.inside(id, file)
                || (!source.catalog.holds(file)
                    && (self
                        .compared
                        .as_ref()
                        .is_some_and(|old| old.inside(id, file))
                        || self
                            .deferred
                            .get(&file)
                            .is_some_and(|above| above.contains(&id))))
        };
        self.hint.affects(relevant) || hints.is_some_and(|queue| queue.affects(relevant))
    }

    pub(super) fn can_start(&self) -> bool {
        !self.next.is_empty() && self.current_plan()
    }

    // Only a change affecting the root holds the entire retry. The survey checks
    // individual files, including pending downloads absent from this listing.
    fn next_survey(&self, hints: Option<&Hints>) -> Option<Instant> {
        let at = self.survey.filter(|_| self.fresh())?;
        if self.surveys.reason.is_some() && self.affected(self.settings.remote, hints) {
            return None;
        }
        Some(at)
    }

    /// Try one file again later, after a new look at the folder. Its journal entry can name the
    /// time, or tell that the user must decide.
    fn fail(
        &mut self,
        profile: &Profile,
        (account, pair): (u64, &str),
        next: Next,
        error: &io::Error,
    ) {
        let (saved, id) = match &next {
            Next::Resume(request) => {
                let saved = profile.operation(account, request).ok();
                let id = saved.as_ref().map(|op| op.mapping.id);
                (saved, id)
            }
            Next::Download(id) => (None, Some(*id)),
        };
        let tally = self.tally.as_ref();
        let listed = tally.and_then(|tally| tally.missing.get(&id?).cloned());
        let (path, retry) = saved.map_or((listed, None), |op| (Some(op.local_path()), op.retry));
        let place = path.as_ref().map(|path| path.display().to_string());
        let name = path.as_ref().and_then(|path| path.file_name());
        let name = name.map_or("a file".into(), |name| name.to_string_lossy());
        let problem = |reason, text: String| {
            eprintln!("{text}");
            Problem {
                path: path.clone(),
                remote: id,
                files: 1,
                ..problem(reason, text)
            }
        };
        let mut wait = None;
        if let Some(retry) = retry {
            let after = retry.automatic_after();
            if after.is_none() {
                let cause = retry.cause();
                let text = format!(
                    "{name} did not arrive after three attempts. {cause} Run \"putio-sync folders retry {pair}\"."
                );
                let held = problem(Reason::GaveUp, text);
                self.held.insert(next.clone(), held);
            }
            wait = after.map_or(Some(WEEK), |at| at.duration_since(profile.now()).ok());
        }
        let reason = (!self.held.contains_key(&next)).then(|| {
            if !read_only(error.kind()) {
                return problem(Reason::Failed, format!("Cannot download {name}: {error}"));
            }
            let place = place.unwrap_or(name.into_owned());
            let text = if folders::is_refused(error) {
                format!(
                    "macOS does not let Sync change {place} or its folder. If one of them is locked in Finder, unlock it there."
                )
            } else {
                format!("Sync cannot write to the folder of {place}. Restore write access to it.")
            };
            problem(Reason::ReadOnly, text)
        });
        let later = self.later.entry(next).or_default();
        later.fail(LONGEST);
        later.reason = reason;
        if let Some(wait) = wait {
            later.until = Some(Instant::now() + wait);
        }
        self.survey = self.survey.into_iter().chain(later.until).min();
    }

    /// Set aside every file that needs as much space. The smallest of the others goes next, so
    /// that a second failure ends the round.
    fn no_space(
        &mut self,
        profile: &Profile,
        (account, name): (u64, &str),
        next: Next,
        error: &io::Error,
    ) {
        let Some(source) = &self.source else {
            return;
        };
        let missing = |next: &Next| profile.missing_bytes(source, next).unwrap_or(0);
        let full = missing(&next);
        if full == 0 {
            return self.fail(profile, (account, name), next, error);
        }
        let others = std::mem::take(&mut self.next).into_iter();
        let others = others.map(|next| (missing(&next), next));
        let (mut others, large): (Vec<_>, Vec<_>) = others.partition(|(size, _)| *size < full);
        others.sort();
        self.next = others.into_iter().map(|(_, next)| next).collect();
        self.aside.extend(large.into_iter().map(|(_, next)| next));
        self.aside.insert(next);
        self.full = Some(self.full.map_or(full, |old| old.min(full)));
        self.space.fail(SHORT);
        eprintln!("Cannot download: {error}");
        let local = self.settings.local.display();
        let text =
            format!("The drive with {local} has no space for these files. Free up space on it.");
        self.space.reason = Some(super::problems::problem(Reason::DiskFull, text));
        self.survey = self.survey.into_iter().chain(self.space.until).min();
    }

    /// A new download got its request. It keeps the wait after earlier failures.
    fn requested(&mut self, file: &Next, request: &Next) {
        self.aside.remove(file);
        self.aside.remove(request);
        if file != request
            && let Some(later) = self.later.remove(file)
        {
            self.later.entry(request.clone()).or_insert(later);
        }
    }

    fn has_space(&mut self) {
        self.full = None;
        self.space = Backoff::default();
    }

    /// One interrupted update has ended. Survey again, because the rest of the pair waits.
    fn undone(&mut self) {
        if std::mem::take(&mut self.undoing) {
            self.survey = Some(Instant::now());
        }
    }

    /// The folders were never compared with put.io, are compared next, or could not be compared.
    pub fn looks(&self) -> bool {
        let due =
            self.survey.is_some_and(|at| at <= Instant::now()) || self.check <= Instant::now();
        self.tally.is_none() || self.scan.pending() || due || self.surveys.reason.is_some()
    }

    /// The version that put.io lists is here now.
    fn arrived(&mut self, file: u64, name: &str, recent: &mut VecDeque<ActivityFile>) {
        if let Some(path) = self.tally.as_mut().and_then(|t| t.missing.remove(&file)) {
            recent.retain(|row| row.pair != name || row.path != path);
            recent.push_front(ActivityFile {
                cancel: None,
                pair: name.to_owned(),
                path,
                state: ActivityState::Downloaded,
            });
            recent.truncate(ACTIVITY_LIMIT);
        }
    }

    /// Whether put.io no longer has this folder.
    pub(super) fn is_gone(&self) -> bool {
        let reason = self.checks.reason.as_ref();
        reason.is_some_and(|reason| reason.reason == Reason::FolderMissing)
    }

    /// Whether nothing more arrives, because this folder is above its limit.
    pub(super) fn is_too_large(&self) -> bool {
        self.next.is_empty() && (self.checks.too_large || self.surveys.too_large)
    }

    /// Whether this is the folder pair of the same name in a snapshot.
    pub(super) fn is_shown(&self, shown: &sync_client::Pair) -> bool {
        self.settings.local == shown.local && self.settings.remote == shown.remote
    }

    /// Nothing in this folder can continue now, for example without space or without its drive.
    fn pause(&mut self, name: &str, action: &str, error: &io::Error) {
        let closed = closed_folder(error);
        let excess = local_excess(error);
        let local = &self.settings.local;
        let refused = denied(local).filter(|_| read_only(error.kind()));
        let (reason, text) =
            if let Some(closed) = closed {
                let closed = closed.display();
                let shown =
                    format!("the folder {closed} here, so it cannot compare any folder of {name}");
                (
                    Reason::Unreadable,
                    Some(folders::refused(error, &shown, false).unwrap_or_else(|| {
                        format!("Sync cannot open {shown}. Restore access to it.")
                    })),
                )
            } else if is_waiting(error) {
                (Reason::Unreadable, Some(error.to_string()))
            } else if root_was_missing(error) {
                (Reason::FolderMissing, Some(missing_folder(local)))
            } else if destination_was_missing(error) {
                (Reason::FolderMissing, None)
            } else if let Some((reason, text)) = refused {
                (reason, Some(text))
            } else {
                let text = excess.map(|excess| large_here(local, excess));
                (Reason::CannotCompare, text)
            };
        let found = trouble(action, reason, error);
        self.aside.extend(self.next.drain(..));
        if self.current_plan() {
            self.plan = Plan::NeedsComparison;
        }
        self.surveys.fail(LONGEST);
        self.surveys.too_large = excess.is_some();
        self.surveys.reason = Some(Problem {
            path: closed.map(Into::into),
            text: text.unwrap_or(found.text),
            ..found
        });
        self.survey = self.surveys.until;
    }
}

/// Counts the bytes that reach the staged file.
struct Counted<'a, W> {
    stage: &'a mut W,
    received: &'a AtomicU64,
}

impl<W: Write> Write for Counted<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.stage.write(bytes)?;
        self.received.fetch_add(count as u64, Ordering::Relaxed);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stage.flush()
    }
}

struct Transfer {
    // A durable request can resume after restart. A button belongs to one worker.
    cancel_token: Option<String>,
    received: Arc<AtomicU64>,
    total: u64,
}

impl Transfer {
    fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed).min(self.total)
    }
}

pub(super) struct Worker {
    // Checking the private stage of a cancelled download uses a slot and a lease.
    transfer: Option<Transfer>,
    cancelling: Option<(u64, sync_client::Responder)>,
    pair: String,
    settings: folders::Pair,
    request: String,
    /// Its ID on put.io.
    file: u64,
    cancel: watch::Sender<bool>,
}

impl Worker {
    pub(super) fn wait_for_cancel(&mut self, account: u64, response: sync_client::Responder) {
        self.cancelling = Some((account, response));
        self.cancel.send_replace(true);
    }
}

fn changed_download() -> io::Error {
    io::Error::other("This download changed. Check Activity and try again.")
}

fn cancel_request(
    profile: &mut Profile,
    account: u64,
    pair: &mut Pair,
    request: &str,
) -> io::Result<()> {
    let source = pair.source.as_ref().ok_or_else(changed_download)?;
    let result = profile.cancel(account, request, || Ok(source.clone()), |_| Ok(()));
    resurvey_after_cancel(pair);
    let op = result?;
    if !matches!(op.outcome, sync_core::profile::Outcome::Cancelled) {
        return Err(changed_download());
    }
    checking_cancelled(pair, op.mapping.id);
    Ok(())
}

// The next survey distinguishes a missing file from a cancelled update.
fn checking_cancelled(pair: &mut Pair, file: u64) {
    if let Some(tally) = &mut pair.tally
        && tally.missing.remove(&file).is_some()
    {
        tally.checking += 1;
    }
}

fn resurvey_after_cancel(pair: &mut Pair) {
    pair.scan = Default::default();
    if pair.current_plan() {
        pair.plan = Plan::NeedsComparison;
    }
    pair.survey = Some(Instant::now());
    pair.queue_id = None;
}

pub(super) struct Downloads {
    moving: Option<sync_core::profile::MoveWake>,
    schedule: Option<Schedule>,
    hints: Option<Hints>,
    /// The account and settings revision that `pairs` belongs to.
    pub(super) current: Option<(u64, u64)>,
    retry_orphans: bool,
    route: Option<Route>,
    pace: Pace,
    pub(super) pairs: BTreeMap<String, Pair>,
    workers: JoinSet<Fetched>,
    #[cfg(test)]
    before_fetch: Option<Box<dyn FnOnce() + Send>>,
    running: HashMap<Id, Worker>,
    recent: VecDeque<ActivityFile>,
    ended: VecDeque<Result<(Id, Fetched), JoinError>>,
    pub(super) offline: Backoff,
    /// Checks wait until downloads had as much time as the last check.
    pub(super) quiet: Instant,
    /// The pair whose file started last. Others go first.
    last: String,
    /// A survey can be followed by many others. A download may start between two of them.
    surveyed: bool,
    /// The list of problems that a client reads page by page, with its token and account.
    pub(super) listed: Option<(String, u64, Vec<Problem>)>,
}

/// More work is ready.
const NOW: Option<Duration> = Some(Duration::ZERO);

impl Downloads {
    pub(super) fn new(schedule: Option<Schedule>) -> Self {
        Self {
            schedule: schedule.filter(|schedule| schedule.at_once > 0),
            moving: None,
            hints: None,
            current: None,
            retry_orphans: false,
            route: None,
            pace: Pace::new(FULL),
            pairs: BTreeMap::new(),
            workers: JoinSet::new(),
            #[cfg(test)]
            before_fetch: None,
            running: HashMap::new(),
            recent: VecDeque::new(),
            ended: VecDeque::new(),
            offline: Backoff::default(),
            quiet: Instant::now(),
            last: String::new(),
            surveyed: false,
            listed: None,
        }
    }

    /// Whether one more file could start.
    pub(super) fn has_slot(&self) -> bool {
        let at_once = self.schedule.map_or(0, |schedule| schedule.at_once);
        self.running.len() < at_once
    }

    pub(super) fn is_on(&self) -> bool {
        self.schedule.is_some()
    }

    pub(super) fn runs(&self, next: &Next) -> bool {
        let mut workers = self.running.values();
        matches!(next, Next::Resume(id) if workers.any(|worker| worker.request == *id))
    }

    pub(super) fn pair(&self, account: u64, shown: &sync_client::Pair) -> Option<&Pair> {
        self.current.filter(|(current, _)| *current == account)?;
        let pair = self.pairs.get(&shown.name);
        pair.filter(|pair| pair.is_shown(shown))
    }

    pub(super) fn cancel_download(
        &mut self,
        profile: &mut Profile,
        state: &sync_client::Snapshot,
        scope: (u64, u64),
        name: &str,
        token: &str,
    ) -> io::Result<Option<&mut Worker>> {
        let (account, revision) = scope;
        if state.account != Some(account)
            || self.current != Some(scope)
            || state.stopped
            || state.revision != revision
        {
            return Err(changed_download());
        }
        let pair = self.pairs.get_mut(name).ok_or_else(changed_download)?;
        if token.starts_with("running:") {
            let worker = self
                .running
                .values_mut()
                .find(|w| {
                    w.pair == name
                        && w.transfer.as_ref().and_then(|t| t.cancel_token.as_deref())
                            == Some(token)
                        && !*w.cancel.borrow()
                        && pair.connects(&w.settings)
                })
                .ok_or_else(changed_download)?;
            return Ok(Some(worker));
        }
        let queue = pair.queue_id.ok_or_else(changed_download)?;
        let file = token
            .strip_prefix(&format!("queued:{queue}:"))
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(changed_download)?;
        let next = Next::Download(file);
        if !pair.current_plan()
            || !pair.next.contains(&next)
            || pair.held.contains_key(&next)
            || pair.affected(file, self.hints.as_ref())
        {
            return Err(changed_download());
        }
        let source = pair.source.as_ref().ok_or_else(changed_download)?;
        let result = profile.cancel_queued_download(source, name, file);
        resurvey_after_cancel(pair);
        result?;
        pair.next.retain(|entry| entry != &next);
        checking_cancelled(pair, file);
        Ok(None)
    }

    pub(super) fn cancel_reply(
        &self,
        profile: &Profile,
        mut fallback: sync_client::Snapshot,
        status: io::Result<sync_client::Snapshot>,
    ) -> sync_client::Snapshot {
        // The cancellation is already durable. A failed folder read must not
        // turn it into a failed command or offer a stale row for another click.
        let mut snapshot = match status {
            Ok(snapshot) => snapshot,
            Err(error) => {
                if let Ok((cursor, _)) = profile.runtime() {
                    fallback.cursor = cursor;
                }
                super::tell(
                    &mut fallback,
                    &format!("Download cancelled. Could not refresh sync status: {error}"),
                );
                return fallback;
            }
        };
        let line = self.show(profile, &mut snapshot);
        snapshot.warning = snapshot.warning.or(line);
        snapshot
    }

    pub(super) fn activity(
        &self,
        profile: &Profile,
        folders: &sync_client::Folders,
    ) -> Vec<ActivityFile> {
        let pairs = folders
            .pairs
            .iter()
            .filter(|shown| !shown.paused && shown.unavailable.is_none())
            .filter_map(|shown| {
                let pair = self.pair(folders.account, shown)?;
                let source = pair.source.as_ref()?;
                (source.catalog.account() == folders.account).then_some((
                    shown.name.as_str(),
                    pair,
                    source,
                ))
            });
        let mut rows = Vec::new();
        for (name, pair, _) in pairs.clone() {
            let Some(tally) = &pair.tally else { continue };
            for worker in self.running.values() {
                let Some(transfer) = &worker.transfer else {
                    continue;
                };
                if worker.pair != name
                    || !pair.connects(&worker.settings)
                    || *worker.cancel.borrow()
                {
                    continue;
                }
                let Some(path) = tally.missing.get(&worker.file) else {
                    continue;
                };
                rows.push(ActivityFile {
                    cancel: transfer.cancel_token.clone(),
                    pair: name.to_owned(),
                    path: path.clone(),
                    state: ActivityState::Downloading {
                        received: transfer.received(),
                        total: transfer.total,
                    },
                });
            }
        }
        rows.sort_by(|a, b| (&a.pair, &a.path).cmp(&(&b.pair, &b.path)));
        rows.truncate(ACTIVITY_LIMIT);
        for (name, pair, source) in pairs.clone() {
            let Some(tally) = &pair.tally else { continue };
            for next in pair.next.iter().take(ACTIVITY_LIMIT) {
                if rows.len() == ACTIVITY_LIMIT {
                    return rows;
                }
                // Only fresh downloads get their size from the catalog alone.
                // A resume would inspect the staged file.
                let Next::Download(id) = next else { continue };
                let Some(path) = tally.missing.get(id) else {
                    continue;
                };
                if pair.held.contains_key(next)
                    || rows.iter().any(|row| row.pair == name && row.path == *path)
                {
                    continue;
                }
                if let Ok(total) = profile.missing_bytes(source, next) {
                    rows.push(ActivityFile {
                        cancel: pair
                            .queue_id
                            .filter(|_| pair.current_plan())
                            .map(|queue| format!("queued:{queue}:{id}")),
                        pair: name.to_owned(),
                        path: path.clone(),
                        state: ActivityState::Waiting { total },
                    });
                }
            }
        }
        for row in &self.recent {
            if rows.len() == ACTIVITY_LIMIT {
                break;
            }
            if pairs.clone().any(|(name, ..)| name == row.pair)
                && !rows
                    .iter()
                    .any(|other| other.pair == row.pair && other.path == row.path)
            {
                rows.push(row.clone());
            }
        }
        rows
    }

    pub(super) fn progress(&self, name: &str, pair: &Pair) -> sync_client::Downloads {
        let mut found = sync_client::Downloads::default();
        let waiting = pair.next.iter().chain(pair.later.keys()).chain(&pair.aside);
        let mut waiting: BTreeSet<_> = waiting.collect();
        waiting.retain(|next| !pair.held.contains_key(next));
        let missing = pair.tally.as_ref().map(|tally| &tally.missing);
        let counts = |id: &u64| missing.is_none_or(|missing| missing.contains_key(id));
        for worker in self.running.values() {
            if worker.pair == name && pair.connects(&worker.settings) && counts(&worker.file) {
                waiting.remove(&Next::Resume(worker.request.clone()));
                let Some(transfer) = &worker.transfer else {
                    continue;
                };
                found.running += 1;
                found.received += transfer.received();
                found.total += transfer.total;
            }
        }
        let held = pair.held.iter().filter(|(next, _)| !self.runs(next));
        let held = held.filter(|(_, held)| held.remote.as_ref().is_none_or(counts));
        found.held = held.count() as u64;
        let left = |missing: &BTreeMap<_, _>| missing.len() as u64 - found.running - found.held;
        found.waiting = missing.map_or(waiting.len() as u64, left);
        found
    }

    /// Look at put.io again. Files that still wait for the user say so again after that.
    pub(super) fn check_now(&mut self, name: &str) {
        if let Some(pair) = self.pairs.get_mut(name) {
            // An explicit retry or restore can change the plan even for an equal listing.
            pair.scan = Default::default();
            pair.held.clear();
            pair.checks = Backoff::default();
            pair.plan = Plan::NeedsListing;
            pair.check = Instant::now();
        }
    }

    /// Look at put.io again, and try every file of this folder pair.
    pub(super) fn retry(&mut self, name: &str) {
        if let Some(pair) = self.pairs.get_mut(name) {
            pair.aside
                .extend(std::mem::take(&mut pair.later).into_keys());
            pair.has_space();
            pair.surveys = Backoff::default();
        }
        self.check_now(name);
    }

    /// Check the folder pairs that hold what the messages named. Something that is in no known
    /// folder can be anywhere.
    fn hear(&mut self, owner: &mut Owner) {
        self.hints = owner.hints().cloned();
        let Some(hints) = &self.hints else {
            return;
        };
        let found = hints.take();
        if found.is_empty() {
            return;
        }
        // A single pair can fall back to a full check if the named folder lacks the
        // new file. With multiple pairs the missing ID could belong to any of them.
        let mut confirm = BTreeSet::new();
        let mut parents = vec![(Some(BTreeSet::new()), BTreeSet::new()); self.pairs.len()];
        let mut reasons = found.reasons;
        let mut placed = |&(id, parent): &(u64, Option<u64>)| {
            let mut placed = false;
            for ((folders, files), pair) in parents.iter_mut().zip(self.pairs.values()) {
                let root = pair.settings.remote;
                if id == root {
                    // Keep the root in the publication hold even when another
                    // message already requests its children and verifies its path.
                    if self.pairs.len() == 1
                        && let Some(source) = &pair.source
                        && source.catalog.can_verify_root(root, parent)
                        && found
                            .items
                            .iter()
                            .any(|&(child, to)| child != root && to == Some(root))
                    {
                        files.insert(root);
                        for &(item, _) in &found.items {
                            // A stale parent can also hide a move of a known file.
                            if item != root {
                                confirm.insert(item);
                            }
                        }
                        return true;
                    }
                    reasons |= FullReason::PairRoot.bit();
                    return false;
                }
                let Some(source) = &pair.source else { continue };
                let known = &source.catalog;
                let inside = |&folder: &u64| known.can_list(root, folder);
                let current = known.file_parent(id).filter(inside);
                let destination = parent.filter(inside);
                if known.holds(id) && current.is_none() {
                    if !inside(&id) || destination.is_none_or(|to| to == id || known.inside(id, to))
                    {
                        reasons |= FullReason::UnsafeItem.bit();
                        return false;
                    }
                    // A folder move changes descendant paths throughout this pair.
                    *folders = None;
                }
                if current.is_some() || destination.is_some() {
                    if let Some(folders) = folders {
                        folders.extend(current);
                        folders.extend(destination);
                    }
                    files.insert(id);
                    placed |= parent.is_none() || destination.is_some();
                }
            }
            if !placed && parent.is_none() && self.pairs.len() == 1 && found.names_parent(id) {
                confirm.insert(id);
                return true;
            }
            if !placed {
                reasons |= match parent {
                    None => FullReason::UnplacedId,
                    Some(_) => FullReason::UnplacedParent,
                }
                .bit();
            }
            placed
        };
        let mut items = found.items.iter();
        let everything = found.everything || !items.all(&mut placed);
        // The first failure already requires all pairs. Only the trace needs later
        // causes; the targeted sets are discarded on this path.
        if everything && Point::observing() {
            for item in items {
                placed(item);
            }
        }
        let now = Instant::now();
        for ((folders, files), pair) in parents.into_iter().zip(self.pairs.values_mut()) {
            pair.hint.reasons |= reasons;
            if folders.is_none() {
                pair.hint.reasons |= FullReason::FolderMove.bit();
            }
            if found.everything {
                pair.hint.note(now, None);
            } else if everything {
                let named = found.items.iter().map(|&(id, _)| id).collect();
                pair.hint.note_files(now, None, named);
            } else if !files.is_empty() {
                pair.hint.confirm.extend(&confirm);
                pair.hint.note_files(now, folders, files);
            } else {
                continue;
            }
            let wait = pair.next_check(self.quiet).saturating_duration_since(now);
            Point::WaitMs.record(wait.as_millis() as u64);
        }
    }

    /// Look again at the pairs whose folders opened late. One that always opens late waits longer
    /// each time.
    fn wake(&mut self, returned: BTreeSet<PathBuf>, now: Instant) {
        let paused = |pair: &&mut Pair| {
            pair.surveys.reason.is_some() && returned.contains(&pair.settings.local)
        };
        for pair in self.pairs.values_mut().filter(paused) {
            let wait = Duration::from_secs(pair.surveys.failures.into());
            pair.survey = pair.survey.min(Some(now + wait));
        }
    }

    /// Ready once a worker ended or a folder opened late.
    pub(super) fn poll_ended(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if self
            .moving
            .as_ref()
            .is_some_and(|wake| wake.poll(cx).is_ready())
        {
            return Poll::Ready(());
        }
        if folders::poll_returned(cx).is_ready() {
            return Poll::Ready(());
        }
        match self.workers.poll_join_next_with_id(cx) {
            Poll::Ready(Some(ended)) => {
                self.ended.push_back(ended);
                Poll::Ready(())
            }
            _ => Poll::Pending,
        }
    }

    fn due_survey(&mut self, now: Instant) -> Option<(&String, &mut Pair)> {
        let hints = self.hints.as_ref();
        self.pairs
            .iter_mut()
            .filter(|(_, pair)| pair.next_survey(hints).is_some_and(|at| at <= now))
            .min_by_key(|(_, pair)| pair.survey)
    }

    fn next_wake(&self) -> Option<Instant> {
        self.pairs
            .values()
            .flat_map(|pair| {
                [
                    Some(pair.next_check(self.quiet)),
                    pair.next_survey(self.hints.as_ref()),
                    pair.next_local(),
                ]
            })
            .flatten()
            .min()
    }

    /// Do one short piece of work, and return how long to wait before the next one. `None` waits
    /// for a command or a worker.
    pub(super) fn step(
        &mut self,
        owner: &mut Owner,
        profile: &mut Profile,
        runtime: &Runtime,
        inbox: &Inbox,
    ) -> io::Result<Option<Duration>> {
        self.wake(folders::returned(), Instant::now());
        let Some(schedule) = self.schedule else {
            return Ok(None);
        };
        let stopped = profile.runtime()?.1;
        let account = owner.account().filter(|_| !stopped);
        if let Some((id, name, result)) = profile.settle_move(account) {
            self.moving = None;
            if account == Some(id)
                && self.current.is_some_and(|(current, _)| current == id)
                && let Some(pair) = self.pairs.get_mut(&name)
            {
                match result {
                    Ok(()) => pair.survey = Some(Instant::now()),
                    Err(error) => pair.pause(&name, "move a file", &error),
                }
            }
            return Ok(NOW);
        }
        if self.current.map(|(current, _)| current) != account {
            self.pause();
        }
        owner.listen(account.and(schedule.events), runtime);
        if let Some(account) = account {
            self.reload(profile, account)?;
            self.hear(owner);
        }
        let ended = self.ended.pop_front();
        if let Some(ended) = ended.or_else(|| self.workers.try_join_next_with_id()) {
            self.settle(profile, ended, |profile| owner.glance(profile))?;
            return Ok(NOW);
        }
        let Some(account) = account else {
            return Ok(None);
        };
        let connected = owner.hints().is_some_and(|hints| hints.connected());
        let now = Instant::now();
        for pair in self.pairs.values_mut() {
            pair.schedule(now, schedule.every, connected);
        }
        let waiting = |pair: &Pair| pair.next_check(self.quiet);
        let due = self
            .pairs
            .iter()
            .filter(|(_, pair)| waiting(pair) <= Instant::now());
        let check = due.min_by_key(|(_, pair)| pair.wanted_check());
        let scheduled = check.is_some_and(|(_, pair)| pair.check <= Instant::now());
        let check = check.map(|(name, _)| name.clone());
        // A message may have arrived while the last comparison was running.
        if !scheduled
            && std::mem::take(&mut self.surveyed)
            && self.start_next(profile, account, runtime)? == NOW
        {
            return Ok(NOW);
        }
        if let Some(name) = check {
            self.check(&name, schedule, owner, profile, runtime, inbox)?;
            return Ok(NOW);
        }
        let reading = profile.reading();
        for pair in self.pairs.values_mut() {
            if pair.reading && !reading {
                pair.reading = false;
                pair.survey = Some(Instant::now());
            }
        }
        if self.compare_next(owner, Instant::now(), profile, account, runtime)? {
            return Ok(NOW);
        }
        if profile.clean_stages(account, |_| Ok(()))? {
            return Ok(NOW);
        }
        let wait = self.start_next(profile, account, runtime)?;
        if wait == NOW {
            return Ok(NOW);
        }
        let reads = self.pairs.values().any(|pair| pair.reading);
        let reads = reads.then_some(Duration::from_secs(1));
        let pairs = self.next_wake().map(remaining);
        let time = owner.trusted_time();
        let cleaning = time.map_or(Ok(false), |now| profile.clean_previous(now))?;
        let cleaning = cleaning.then_some(Duration::from_secs(1));
        Ok(pairs
            .into_iter()
            .chain(reads)
            .chain(wait)
            .chain(cleaning)
            .min())
    }

    // Only bracket synchronous, single-pair work. Commands, settings changes
    // and cleanup across pairs must still invalidate a suspended comparison.
    fn scan_cursor(&self, profile: &Profile) -> Option<u64> {
        if self.pairs.values().any(|pair| pair.scan.pending()) {
            return profile.runtime().ok().map(|(cursor, _)| cursor);
        }
        None
    }

    // Missing either reading leaves the old cursor in place. The next poll
    // still requires an exact match, and settlement can always finish.
    fn progressed(
        pairs: &mut BTreeMap<String, Pair>,
        profile: &Profile,
        name: &str,
        before: Option<u64>,
    ) {
        if let Some(before) = before
            && let Ok((after, false)) = profile.runtime()
            && before != after
        {
            for pair in pairs.values_mut() {
                pair.scan.other_pair_progress(name, before, after);
            }
        }
    }

    fn compare_next(
        &mut self,
        owner: &mut Owner,
        now: Instant,
        profile: &mut Profile,
        account: u64,
        runtime: &Runtime,
    ) -> io::Result<bool> {
        let hints = self.hints.clone();
        let before = self.scan_cursor(profile);
        let Some((name, pair)) = self.due_survey(now) else {
            return Ok(false);
        };
        let outdated = survey(name, pair, profile, account, hints.as_ref());
        let crossed = pair.current_plan() && pair.check <= Instant::now();
        if before.is_some() && !pair.scan.pending() {
            let name = name.clone();
            Self::progressed(&mut self.pairs, profile, &name, before);
        }
        self.cancel(|worker| {
            outdated.contains(&worker.request)
                && self
                    .pairs
                    .get(&worker.pair)
                    .is_some_and(|pair| !pair.affected(worker.file, hints.as_ref()))
        });
        self.moving = profile.move_wake();
        // A long comparison can consume the entire interval. Give this turn its one
        // start before the next listing replaces the plan. No command intervenes.
        if crossed {
            self.hear(owner);
            self.start_next(profile, account, runtime)?;
        } else {
            self.surveyed = true;
        }
        Ok(true)
    }

    /// Start a file if one may start now. Otherwise return how long to wait, if a limit says so.
    fn start_next(
        &mut self,
        profile: &mut Profile,
        account: u64,
        runtime: &Runtime,
    ) -> io::Result<Option<Duration>> {
        if !self.has_slot() {
            return Ok(None);
        }
        let (limits, now) = (profile.deadlines(), SystemTime::now());
        let limit = limits.api(now)?.max(limits.media(now)?);
        let limit = limit.and_then(|at| at.duration_since(now).ok());
        let offline = self.offline.until.filter(|_| self.offline.waits());
        if let Some(wait) = limit.or_else(|| offline.map(remaining)) {
            return Ok(Some(wait.max(Duration::from_millis(1))));
        }
        let before = self.scan_cursor(profile);
        if !self.start(profile, account, runtime) {
            return Ok(None);
        }
        Self::progressed(&mut self.pairs, profile, &self.last, before);
        Ok(NOW)
    }

    /// Stop every worker and forget the queues. The journal keeps every download.
    fn pause(&mut self) {
        self.cancel_all();
        self.pairs.clear();
        self.recent.clear();
        self.current = None;
        self.retry_orphans = false;
        self.route = None;
        self.hints = None;
        self.offline = Backoff::default();
    }

    pub(super) fn cancel_all(&self) {
        self.cancel(|_| true);
    }

    fn cancel(&self, matches: impl Fn(&Worker) -> bool) {
        for worker in self.running.values().filter(|worker| matches(worker)) {
            worker.cancel.send_replace(true);
        }
    }

    /// Follow a changed account or changed settings.
    fn reload(&mut self, profile: &mut Profile, account: u64) -> io::Result<()> {
        let current = Some((account, profile.current()?.0));
        if self.current == current {
            if self.retry_orphans {
                self.drop_orphans(profile, account)?;
            }
            return Ok(());
        }
        let wanted = profile.download_pairs(account)?;
        self.pace.set(profile.current()?.1);
        let mut old = std::mem::take(&mut self.pairs);
        // Activity rows carry only the pair name. Check both folders before reusing it.
        let same_account = self.current.is_some_and(|(id, _)| id == account);
        self.recent.retain(|row| {
            let Some(pair) = old.get(&row.pair) else {
                return false;
            };
            same_account
                && wanted
                    .iter()
                    .any(|(name, settings)| *name == row.pair && pair.connects(settings))
        });
        for (name, mut settings) in wanted {
            let limit = settings.download_limit_kib.take();
            let kept = old.remove(&name).filter(|pair| pair.connects(&settings));
            let mut pair = kept.unwrap_or_else(|| Pair::new(settings.clone()));
            pair.scan = Default::default();
            if pair.settings != settings {
                pair.settings = settings;
                pair.plan = Plan::NeedsListing;
                pair.check = Instant::now();
                pair.checks = Backoff::default();
            }
            pair.pace.set(limit.unwrap_or(FULL));
            pair.survey = Some(Instant::now());
            self.pairs.insert(name, pair);
        }
        self.cancel(|worker| {
            let pair = self.pairs.get(&worker.pair);
            pair.is_none_or(|pair| !pair.connects(&worker.settings))
        });
        self.offline = Backoff::default();
        self.current = current;
        self.drop_orphans(profile, account)
    }

    fn drop_orphans(&mut self, profile: &mut Profile, account: u64) -> io::Result<()> {
        let result = profile.drop_orphans(account);
        self.retry_orphans = result.is_err();
        result
    }

    fn check(
        &mut self,
        name: &str,
        schedule: Schedule,
        owner: &mut Owner,
        profile: &mut Profile,
        runtime: &Runtime,
        inbox: &Inbox,
    ) -> io::Result<()> {
        let mut pending = owner.peek(profile)?;
        let line = self.show(profile, &mut pending);
        pending.warning = pending.warning.or(line);
        self.show_check(name, &mut pending);
        let Some(pair) = self.pairs.get_mut(name) else {
            return Ok(());
        };
        let (start, limits) = (Instant::now(), profile.deadlines());
        let mut scan = std::mem::take(&mut pair.scan);
        pair.plan = Plan::NeedsListing;
        if pair.hint.at().is_some() {
            // Settings may have supplied a listing before the message.
            owner.fresh = None;
        }
        let due = pair.check <= start;
        let retry = pair.checks.failures != 0;
        let direct = pair
            .source
            .as_ref()
            .map(|source| (source.catalog.as_ref(), &pair.hint))
            .filter(|_| !due && !retry);
        let hints = owner.hints().cloned();
        let mut reasons = pair.hint.reasons;
        if pair.source.is_none() {
            reasons |= FullReason::NoSource.bit();
        }
        if due {
            reasons |= FullReason::Due.bit();
        }
        if retry {
            reasons |= FullReason::Retry.bit();
        }
        let listing = owner.listing(profile, pair.settings.remote, direct, reasons);
        match runtime.block_on(attend(
            inbox,
            None,
            &Ok(pending),
            &limits,
            hints.as_ref(),
            listing,
        )) {
            Ok(Ok((catalog, route))) => {
                pair.place = path(&catalog, pair.settings.remote);
                let source = Source::new(catalog, BTreeMap::new())?;
                scan.relisted(&source.catalog);
                pair.scan = scan;
                pair.source = Some(source);
                let connected = hints.as_ref().is_some_and(|hints| hints.connected());
                if due {
                    pair.surveys.end();
                }
                pair.checked(start, Instant::now(), schedule, connected);
                self.route = Some(route);
                self.offline = Backoff::default();
            }
            Ok(Err(error)) => {
                pair.checks.fail(LONGEST);
                let mut reason = trouble("check put.io", Reason::CannotCheck, &error);
                if is_gone(&error) {
                    let text = folders::gone(name, pair.place.as_deref());
                    reason = problem(Reason::FolderMissing, text);
                }
                let large = too_large(&error);
                pair.checks.too_large = large.is_some();
                if let Some(large) = large {
                    reason = problem(Reason::CannotCheck, large_on_putio(name, large));
                }
                // The list has one entry for a limit of the whole account.
                pair.checks.reason = (!limited_api(profile)).then_some(reason);
            }
            Err(_) => (),
        }
        if !pair.fresh()
            && let Some((account, _)) = self.current
        {
            profile.end_move_sweep(account, name);
        }
        self.quiet = Instant::now() + start.elapsed();
        Ok(())
    }

    fn next_pair(&self) -> Option<&str> {
        let after = self.pairs.range::<str, _>((
            std::ops::Bound::Excluded(self.last.as_str()),
            std::ops::Bound::Unbounded,
        ));
        after
            .chain(&self.pairs)
            .find(|(_, pair)| pair.can_start())
            .map(|(name, _)| name.as_str())
    }

    /// Start the next file, folder pairs in turn. Return whether anything changed.
    fn start(&mut self, profile: &mut Profile, account: u64, runtime: &Runtime) -> bool {
        let Some(name) = self.next_pair().map(str::to_owned) else {
            return false;
        };
        self.last.clone_from(&name);
        let Some(pair) = self.pairs.get_mut(&name) else {
            return false;
        };
        let (Some(next), Some(source), Some(route)) =
            (pair.next.pop_front(), pair.source.clone(), &self.route)
        else {
            pair.next.clear();
            return false;
        };
        let missing = profile.missing_bytes(&source, &next).unwrap_or(0);
        let mut key = next.clone();
        let begun = begin(profile, account, &name, &mut key, &source);
        pair.requested(&next, &key);
        let begun = match begun {
            Ok(Some(Started::Settled(op)))
                if matches!(op.outcome, Outcome::CleanupPending { .. }) =>
            {
                resurvey_after_cancel(pair);
                return true;
            }
            Ok(Some(Started::Settled(op))) => {
                let stale = || pair.affected(op.mapping.id, self.hints.as_ref());
                match publish(profile, account, &op.id, &source, stale, |_| Ok(())) {
                    Ok(false) => {
                        pair.aside.insert(key);
                        return true;
                    }
                    result => result.map(|_| None),
                }
            }
            Ok(Some(Started::Fetch(fetch))) => Ok(Some(fetch)),
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        };
        match begun {
            Ok(Some(fetch)) => {
                if pair.full.is_some_and(|full| missing >= full) {
                    pair.has_space();
                }
                let (cancel, cancelled) = watch::channel(false);
                let (route, limits) = (route.clone(), profile.deadlines());
                let paces = [self.pace.clone(), pair.pace.clone()];
                let cancelling =
                    matches!(fetch.operation().outcome, Outcome::CleanupPending { .. });
                let request = fetch.operation().id.clone();
                let file = fetch.operation().mapping.id;
                let total = fetch.operation().version().size;
                let received = Arc::new(AtomicU64::new(total.saturating_sub(missing)));
                let counter = Arc::clone(&received);
                let handle = runtime.handle().clone();
                #[cfg(test)]
                let gate = self.before_fetch.take();
                let worker = self.workers.spawn_blocking_on(
                    move || {
                        #[cfg(test)]
                        if let Some(gate) = gate {
                            gate();
                        }
                        let stop = || *cancelled.borrow();
                        fetch.run(stop, |op, offset, stage| {
                            counter.store(offset, Ordering::Relaxed);
                            let mut stage = Counted {
                                stage,
                                received: &counter,
                            };
                            let size = op.version().size;
                            if offset == size {
                                return Ok(());
                            }
                            let file = op.mapping.id;
                            let fetched = route.fetch(
                                limits,
                                file,
                                (offset, size),
                                &mut stage,
                                paces,
                                cancelled.clone(),
                            );
                            handle.block_on(fetched)
                        })
                    },
                    runtime.handle(),
                );
                let worker_id = worker.id();
                self.running.insert(
                    worker_id,
                    Worker {
                        transfer: (!cancelling).then(|| Transfer {
                            cancel_token: getrandom::u64()
                                .ok()
                                .map(|nonce| format!("running:{nonce}")),
                            received,
                            total,
                        }),
                        cancelling: None,
                        settings: pair.settings.clone(),
                        pair: name,
                        request,
                        file,
                        cancel,
                    },
                );
            }
            Ok(None) => {
                pair.undone();
                let done = match &key {
                    Next::Resume(request) => profile.operation(account, request).ok(),
                    Next::Download(_) => None,
                };
                if let Some(op) = done {
                    pair.arrived(op.mapping.id, &name, &mut self.recent);
                }
                pair.later.remove(&key);
            }
            Err(error) => {
                if limited(profile, &error) {
                    pair.next.push_back(key);
                } else if error.kind() == io::ErrorKind::StorageFull {
                    pair.no_space(profile, (account, &name), key, &error);
                } else if destination_was_missing(&error) || is_waiting(&error) {
                    pair.next.push_front(key);
                    pair.pause(&name, "download", &error);
                } else {
                    pair.fail(profile, (account, &name), key, &error);
                }
            }
        }
        true
    }

    fn finish_cancel(
        &mut self,
        profile: &mut Profile,
        account: u64,
        worker: &Worker,
    ) -> io::Result<sync_client::Snapshot> {
        // The revision guarded the click. A limit change while the writer stopped
        // must not revive the exact request that the user already cancelled.
        let mut state = super::glance(profile, None, None, None)?;
        if self.current != Some((account, state.revision)) || state.stopped {
            return Err(changed_download());
        }
        let pair = self
            .pairs
            .get_mut(&worker.pair)
            .filter(|pair| pair.connects(&worker.settings))
            .ok_or_else(changed_download)?;
        cancel_request(profile, account, pair, &worker.request)?;
        state.account = Some(account);
        Ok(state)
    }

    /// Publish a finished file, or decide when to continue. After a pause, only record how the
    /// download ended.
    fn settle(
        &mut self,
        profile: &mut Profile,
        ended: Result<(Id, Fetched), JoinError>,
        glance: impl FnOnce(&Profile) -> io::Result<sync_client::Snapshot>,
    ) -> io::Result<()> {
        let id = match &ended {
            Ok((id, _)) => *id,
            Err(error) => error.id(),
        };
        let Some(mut worker) = self.running.remove(&id) else {
            return Ok(());
        };
        let cancelled = *worker.cancel.borrow();
        let before = self.scan_cursor(profile);
        let next = Next::Resume(worker.request.clone());
        let now = profile.now();
        let finished = match ended {
            Ok((_, fetched)) => profile.finish_fetch(fetched, now, |_| Ok(())),
            Err(error) => Err(io::Error::other(error)),
        };
        if let Some((account, response)) = worker.cancelling.take() {
            // finish_fetch has released the writer's lease. Never publish this result,
            // even if it finished just before the cancellation signal.
            let reply = self
                .finish_cancel(profile, account, &worker)
                .map(|state| self.cancel_reply(profile, state, glance(profile)));
            if let Err(error) = response.reply(reply.map_err(|e| e.to_string())) {
                eprintln!("Service connection closed: {}", error.kind());
            }
        }
        let Some((account, _)) = self.current else {
            return Ok(());
        };
        let pair = self.pairs.get_mut(&worker.pair);
        let Some(pair) = pair.filter(|pair| pair.connects(&worker.settings)) else {
            return self.drop_orphans(profile, account);
        };
        if cancelled {
            pair.aside.insert(next);
            pair.survey = Some(Instant::now());
            return self.drop_orphans(profile, account);
        }
        let result = match (&finished, &pair.source) {
            (Ok(op), _) if matches!(op.outcome, Outcome::CleanupPending { .. }) => {
                // A recovery worker only checked the private file. The next
                // survey rechecks it by name before finishing cancellation.
                resurvey_after_cancel(pair);
                return Ok(());
            }
            (Ok(_), Some(source)) => {
                let stale =
                    || !pair.current_plan() || pair.affected(worker.file, self.hints.as_ref());
                publish(profile, account, &worker.request, source, stale, |_| Ok(()))
            }
            _ => finished.map(|_| false),
        };
        match result {
            Ok(false) => {
                pair.aside.insert(next);
            }
            Ok(true) => {
                self.offline = Backoff::default();
                pair.undone();
                pair.later.remove(&next);
                pair.aside.remove(&next);
                pair.arrived(worker.file, &worker.pair, &mut self.recent);
            }
            Err(error) if error.kind() == io::ErrorKind::NotConnected => {
                self.offline.fail(SHORT);
                eprintln!("Downloads wait: {error}");
                pair.next.push_back(next);
            }
            Err(error) if limited(profile, &error) => pair.next.push_back(next),
            Err(error) if error.kind() == io::ErrorKind::StorageFull => {
                pair.no_space(profile, (account, &worker.pair), next, &error);
            }
            Err(error) if is_waiting(&error) => {
                pair.aside.insert(next);
                pair.pause(&worker.pair, "download", &error);
            }
            Err(error) => pair.fail(profile, (account, &worker.pair), next, &error),
        }
        Self::progressed(&mut self.pairs, profile, &worker.pair, before);
        Ok(())
    }
}

fn remaining(at: Instant) -> Duration {
    at.saturating_duration_since(Instant::now())
}

/// The deadline of the account already delays every download.
fn limited(profile: &Profile, error: &io::Error) -> bool {
    let now = SystemTime::now();
    error.kind() == io::ErrorKind::WouldBlock
        && (limited_api(profile) || active(profile.deadlines().media(now), now))
}

fn limited_api(profile: &Profile) -> bool {
    let now = SystemTime::now();
    active(profile.deadlines().api(now), now)
}

fn active(deadline: io::Result<Option<SystemTime>>, now: SystemTime) -> bool {
    deadline.is_ok_and(|at| at.is_some_and(|at| at > now))
}

/// Compare the folders, and return the running downloads that put.io no longer lists.
fn survey(
    name: &str,
    pair: &mut Pair,
    profile: &mut Profile,
    account: u64,
    hints: Option<&Hints>,
) -> Vec<String> {
    pair.survey = None;
    pair.reading = false;
    let Some(source) = &pair.source else {
        return Vec::new();
    };
    let mut scan = std::mem::take(&mut pair.scan);
    let missing = std::cell::RefCell::new(BTreeSet::new());
    let pending = |id| {
        if !source.catalog.holds(id) {
            missing.borrow_mut().insert(id);
        }
        pair.affected(id, hints)
    };
    match profile.scheduled_survey(account, name, source, pending, &mut scan) {
        Ok(None) => {
            pair.scan = scan;
            pair.plan = Plan::NeedsComparison;
            pair.survey = Some(Instant::now() + Duration::from_millis(50));
            Vec::new()
        }
        Ok(Some(survey)) => {
            if !survey.undoing {
                let missing = missing.into_inner();
                pair.deferred.retain(|id, _| missing.contains(id));
                if let Some(old) = pair.compared.replace(source.catalog.clone()) {
                    for id in missing.into_iter().filter(|id| old.holds(*id)) {
                        pair.deferred.insert(id, old.ancestors(id).collect());
                    }
                }
            }
            pair.plan = Plan::Ready;
            pair.surveys = Backoff::default();
            pair.skipped = survey.kept.iter().map(|kept| explain(name, kept)).collect();
            pair.tally = survey.tally;
            pair.reading = survey.checking;
            pair.undoing = survey.undoing;
            let again = survey.again || survey.dropping || survey.removed.is_some();
            pair.next = survey.next;
            pair.queue_id = getrandom::u64().ok();
            pair.aside.clear();
            let stuck = survey.stuck.into_iter();
            let stuck: Vec<_> = stuck.map(|(id, error)| (Next::Resume(id), error)).collect();
            let offered = pair.next.iter().chain(stuck.iter().map(|(next, _)| next));
            let offered: BTreeSet<_> = offered.collect();
            pair.later.retain(|next, _| offered.contains(next));
            pair.held.retain(|next, _| offered.contains(next));
            pair.next
                .retain(|next| !pair.later.get(next).is_some_and(Backoff::waits));
            let (failed, fresh): (Vec<_>, Vec<_>) = pair
                .next
                .drain(..)
                .partition(|next| pair.later.contains_key(next));
            pair.next = fresh.into_iter().chain(failed).collect();
            if let Some(full) = pair.full {
                let too_large = |next: &Next| {
                    let missing = profile.missing_bytes(source, next);
                    missing.is_ok_and(|missing| missing >= full)
                };
                if !pair.next.iter().any(too_large) {
                    pair.has_space();
                } else if pair.space.waits() {
                    let next = pair.next.drain(..);
                    let (large, next): (Vec<_>, Vec<_>) = next.partition(too_large);
                    pair.aside.extend(large);
                    pair.next = next.into();
                }
            }
            let waiting = pair.later.values().chain([&pair.space]);
            let waiting = waiting.filter(|later| later.waits());
            pair.survey = waiting.filter_map(|later| later.until).min();
            if again {
                pair.survey = Some(Instant::now());
            }
            for (next, error) in stuck {
                if !pair.later.get(&next).is_some_and(Backoff::waits) {
                    pair.fail(profile, (account, name), next, &error);
                }
            }
            survey.outdated
        }
        Err(error) => {
            pair.pause(name, "compare the folders", &error);
            Vec::new()
        }
    }
}

/// Record the request, reserve its space and open its staged file. `next` becomes the request.
fn begin(
    profile: &mut Profile,
    account: u64,
    pair: &str,
    next: &mut Next,
    source: &Source,
) -> io::Result<Option<Started>> {
    let request = match next {
        Next::Resume(request) => request.clone(),
        Next::Download(file) => {
            let Some(request) = profile.request_download(source, pair, *file, |_| Ok(()))? else {
                return Ok(None);
            };
            *next = Next::Resume(request.clone());
            request
        }
    };
    let now = profile.now();
    let read = || Ok(source.clone());
    profile
        .start_fetch(account, &request, now, read, |_| Ok(()))
        .map(Some)
}

fn publish(
    profile: &mut Profile,
    account: u64,
    request: &str,
    source: &Source,
    stale: impl Fn() -> bool,
    mut observe: impl FnMut(Boundary) -> io::Result<()>,
) -> io::Result<bool> {
    let result = (|| {
        if stale() {
            return Ok(false);
        }
        let read = || Ok(source.clone());
        let now = profile.now();
        profile.advance(account, request, Goal::Verify, now, read, &mut observe)?;
        if stale() {
            return Ok(false);
        }
        profile.commit_download(source, request, stale, |step| {
            if step == Boundary::Installed {
                Point::Installed.record(1);
            }
            observe(step)
        })
    })();
    match &result {
        Ok(true) => Point::CommitReturned,
        Ok(false) => Point::Deferred,
        Err(_) => Point::Failed,
    }
    .record(1);
    result
}

#[test]
fn downloads_that_fail_together_wait_once() {
    let mut offline = Backoff::default();
    for _ in 0..4 {
        offline.fail(SHORT);
    }
    let wait = remaining(offline.until.expect("a wait"));
    assert!(wait <= Duration::from_secs(1));
    offline.until = Some(Instant::now());
    offline.fail(SHORT);
    let wait = remaining(offline.until.expect("a wait"));
    assert!(wait > Duration::from_secs(1) && wait <= Duration::from_secs(2));
}

#[test]
fn steps_that_fail_wait_longer_up_to_a_limit() {
    let mut failed = Backoff::default();
    let error = || Err(io::Error::other("database is locked"));
    for wanted in [1, 2, 4, 8, 16, 32, 60, 60] {
        for _ in 0..2 {
            let wait = failed.after(error()).expect("another step");
            assert_eq!(wait.as_secs_f64().ceil() as u64, wanted);
        }
        failed.until = Some(Instant::now());
    }
    assert_eq!(failed.after(Ok(None)), None);
    assert_eq!(failed.failures, 0);
}

#[cfg(test)]
fn films() -> folders::Pair {
    folders::Pair {
        local: "/films".into(),
        remote: 1,
        mode: folders::Mode::Download,
        download_limit_kib: None,
        exclude: Vec::new(),
    }
}

#[test]
fn a_follow_up_after_three_quiet_minutes_gets_a_fresh_check_within_ten_seconds() {
    for quiet in [360, 180] {
        let (first, second) = listings_after(Duration::from_secs(quiet));
        assert!(
            second - first <= Duration::from_secs(10),
            "after {quiet}s quiet: first listing {first:?}, next listing {second:?}"
        );
    }
}

#[cfg(test)]
fn listings_after(quiet: Duration) -> (Duration, Duration) {
    let schedule = Schedule::SHIPPED;
    let settle = schedule.events.unwrap().settle;
    let mut pair = Pair::new(films());
    let mut now = pair.check;
    pair.checked(now, now, schedule, false);
    // Opening the connection and three separate changes in the same pair.
    for parents in [
        None,
        Some([1].into()),
        Some([1].into()),
        Some([1, 2].into()),
    ] {
        now += settle;
        pair.hint.note(now, parents);
        now = now.max(pair.next_check(now));
        pair.checked(now, now, schedule, true);
    }
    let created = now + quiet;
    let listed = created + settle;
    pair.hint.note_files(listed, Some([2].into()), [3].into());
    assert!(pair.next_check(listed) <= listed);
    // A second creation misses the snapshot while the response is in flight.
    let took = Duration::from_millis(100);
    pair.checked(listed, listed + took, schedule, true);
    let batch = listed + settle;
    pair.hint.note_files(batch, Some([2].into()), [4].into());
    let retry = batch.max(pair.next_check(listed + took * 2));
    (listed - created, retry - created)
}

#[test]
fn messages_leave_the_full_check_and_local_retries_on_time() {
    let mut pair = Pair::new(films());
    let start = pair.check;
    let minute = Duration::from_secs(60);
    let schedule = Schedule::SHIPPED;
    assert_eq!(pair.next_check(start), start);
    pair.checked(start, start, schedule, false);
    assert_eq!(pair.next_check(start), start + minute * 15);
    let open = start + Duration::from_secs(3);
    pair.hint.note(open, None);
    assert!(pair.next_check(start) <= open);
    pair.checked(open, open, schedule, true);
    let due = open + minute * 120;
    assert_eq!(pair.next_check(start), due);
    let file = Next::Download(1);
    for n in 1..=120 {
        let now = start + minute * n;
        let wait = now + LONGEST;
        pair.later.entry(file.clone()).or_default().until = Some(wait);
        pair.survey = None;
        pair.schedule(now, schedule.every, true);
        assert_eq!(pair.survey, (n % 15 == 0).then_some(now));
        let parents = (n % 10 != 0).then(|| [1].into());
        pair.hint.note(now, parents);
        assert!(pair.next_check(start) <= now);
        pair.checked(now, now, schedule, true);
        assert_eq!(pair.later[&file].until, (n % 15 != 0).then_some(wait));
        assert_eq!(pair.next_check(start), due);
    }
    pair.hint.note(due, Some([1].into()));
    assert_eq!(pair.next_check(start), due);
    pair.checked(due, due, schedule, true);
    assert_eq!(pair.next_check(start), due + minute * 120);
}

#[test]
fn a_failed_full_listing_holds_periodic_work_until_recovery() {
    let mut pair = Pair::new(films());
    let start = pair.check;
    let schedule = Schedule::SHIPPED;
    let step = schedule.every;
    pair.checked(start, start, schedule, true);
    let due = start + step * 8;
    let file = Next::Download(1);
    let wait = due + WEEK;
    pair.later.entry(file.clone()).or_default().until = Some(wait);
    pair.survey = None;
    // The daemon woke late. The full listing must run before a missed local comparison.
    pair.schedule(due, step, true);
    assert_eq!(pair.next_full(start), due);
    for n in 0..2 {
        let now = due + step * n;
        let retry = now + step;
        pair.checks.failures += 1;
        pair.checks.until = Some(retry);
        pair.schedule(now, step, true);
        assert_eq!(pair.next_check(start), retry);
        assert_eq!(pair.next_local(), None);
        assert_eq!(pair.survey, None);
        assert_eq!(pair.later[&file].until, Some(wait));
    }
    let back = due + step * 2;
    pair.checked(back, back, schedule, true);
    assert_eq!(pair.survey, Some(back));
    assert_eq!(pair.later[&file].until, None);
    assert_eq!(pair.next_local(), Some(back + step));
    assert_eq!(pair.next_full(start), back + step * 8);
}

#[test]
fn a_failed_hint_blocks_the_local_tick_until_recovery() {
    let schedule = Schedule::SHIPPED;
    let mut downloads = Downloads::new(Some(schedule));
    let mut films = Pair::new(films());
    let mut shows = Pair::new(films.settings.clone());
    let start = shows.check;
    let tick = start + schedule.every;
    for pair in [&mut films, &mut shows] {
        pair.checked(start, start, schedule, true);
        pair.survey = None;
    }
    films.hint.note(tick, Some([2].into()));
    films.schedule(tick, schedule.every, true);
    assert!(films.next_check(start) <= tick);
    assert_eq!(films.survey, Some(tick));
    let retry = tick + Duration::from_secs(1);
    films.plan = Plan::NeedsListing;
    films.checks.failures = 1;
    films.checks.until = Some(retry);
    films.schedule(tick, schedule.every, true);
    downloads.pairs.insert("films".into(), films);
    assert!(downloads.due_survey(tick).is_none());
    assert_eq!(downloads.next_wake(), Some(retry));

    shows.schedule(tick, schedule.every, true);
    downloads.pairs.insert("shows".into(), shows);
    assert_eq!(downloads.next_wake(), Some(tick));
    let (name, pair) = downloads.due_survey(tick).unwrap();
    assert_eq!(name, "shows");
    pair.survey = None;
    assert!(downloads.due_survey(retry).is_none());
    assert_eq!(downloads.next_wake(), Some(retry));

    let pair = downloads.pairs.get_mut("films").unwrap();
    pair.checked(retry, retry, schedule, true);
    assert_eq!(downloads.next_wake(), Some(retry));
    let (name, pair) = downloads.due_survey(retry).unwrap();
    assert_eq!(name, "films");
    pair.survey = None;
    assert_eq!(downloads.next_wake(), Some(tick + schedule.every));
}

#[test]
fn a_failed_targeted_listing_requires_fresh_data_before_the_local_tick() {
    let mut pair = Pair::new(films());
    let start = pair.check;
    let schedule = Schedule::SHIPPED;
    let step = schedule.every;
    pair.checked(start, start, schedule, true);
    pair.survey = None;
    pair.hint.note(start, Some([2].into()));
    assert_eq!(pair.next_full(start), start + step * 8);
    pair.checks.failures = 1;
    let retry = start + step * 2;
    pair.checks.until = Some(retry);
    pair.schedule(start + step, step, true);
    assert_eq!(pair.next_full(start), retry);
    assert_eq!(pair.next_local(), None);
    assert_eq!(pair.survey, None);
    pair.checked(retry, retry, schedule, true);
    pair.schedule(retry, step, true);
    assert_eq!(pair.next_local(), Some(retry + step));
    let allowed = retry + step + Duration::from_secs(10);
    pair.surveys.until = Some(allowed);
    assert_eq!(pair.next_local(), Some(allowed));
}

#[test]
fn a_long_connection_ends_then_returns() {
    let mut pair = Pair::new(films());
    let start = pair.check;
    let minute = Duration::from_secs(60);
    let schedule = Schedule::SHIPPED;
    pair.checked(start, start, schedule, true);
    for n in 1..=6 {
        pair.schedule(start + minute * (15 * n), schedule.every, true);
    }
    let lost = start + minute * 91;
    pair.schedule(lost, schedule.every, false);
    let due = start + minute * 105;
    assert_eq!(pair.next_check(start), due);
    assert_eq!(pair.next_local(), None);
    pair.checks.until = Some(due + minute);
    pair.schedule(due, schedule.every, false);
    assert_eq!(pair.next_check(start), due + minute);
    assert_eq!(pair.next_local(), None);
    pair.checks = Backoff::default();
    pair.checked(due + minute, due + minute, schedule, false);
    assert_eq!(pair.next_check(start), due + minute * 16);
    let back = due + minute * 2;
    pair.hint.note(back, None);
    assert!(pair.next_check(start) <= back);
    pair.checked(back, back, schedule, true);
    assert_eq!(pair.next_check(start), back + minute * 120);
    pair.check = back;
    pair.schedule(back, schedule.every, true);
    assert_eq!(pair.next_check(start), back);
}

#[test]
fn recent_activity_keeps_only_the_latest_arrival_per_path_until_pause() {
    let mut downloads = Downloads::new(Some(Schedule::SHIPPED));
    let mut pair = Pair::new(films());
    pair.tally = Some(Tally::default());
    for id in 0..=ACTIVITY_LIMIT as u64 {
        for _ in 0..2 {
            pair.tally
                .as_mut()
                .unwrap()
                .missing
                .insert(id, format!("dir/{id}").into());
            pair.arrived(id, "films", &mut downloads.recent);
        }
    }
    assert_eq!(downloads.recent.len(), ACTIVITY_LIMIT);
    assert_eq!(
        downloads.recent.back().unwrap().path,
        PathBuf::from("dir/1")
    );
    downloads.pause();
    assert!(downloads.recent.is_empty());
}

#[cfg(test)]
impl Pair {
    fn wait_for_scan(&self, deadline: Instant) -> bool {
        if !self.scan.pending() {
            return false;
        }
        let due = self.survey.expect("pending walk");
        assert!(due < deadline, "directory walk did not finish");
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        assert!(Instant::now() < deadline, "directory walk did not finish");
        true
    }

    fn survey_until_complete(&mut self, name: &str, profile: &mut Profile) -> Vec<String> {
        let deadline = Instant::now() + SHORT;
        loop {
            let outdated = survey(name, self, profile, 7, None);
            if !self.wait_for_scan(deadline) {
                return outdated;
            }
            assert!(outdated.is_empty());
        }
    }
}

#[cfg(test)]
impl Downloads {
    fn finish_scan(
        &mut self,
        name: &str,
        deadline: Instant,
        owner: &mut Owner,
        profile: &mut Profile,
        runtime: &Runtime,
    ) -> io::Result<()> {
        while self.pairs[name].wait_for_scan(deadline) {
            let now = Instant::now();
            assert_eq!(self.due_survey(now).unwrap().0, name);
            assert!(self.compare_next(owner, now, profile, 7, runtime)?);
        }
        Ok(())
    }

    fn compare_until_complete(
        &mut self,
        name: &str,
        now: Instant,
        owner: &mut Owner,
        profile: &mut Profile,
        runtime: &Runtime,
    ) -> io::Result<()> {
        let deadline = Instant::now() + SHORT;
        assert_eq!(self.due_survey(now).unwrap().0, name);
        assert!(self.compare_next(owner, now, profile, 7, runtime)?);
        self.finish_scan(name, deadline, owner, profile, runtime)
    }
}

#[test]
fn a_cancelled_update_is_held_back_in_status() -> io::Result<()> {
    use folders::{Catalog, Entry, FileId};
    use std::fs;
    use sync_core::planner::Version;

    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let root = base.join("profile");
    let local = base.join("films");
    fs::create_dir(&root)?;
    fs::create_dir(&local)?;
    let initial = "download_limit_kib = 100\n";
    fs::write(root.join("config.toml"), initial)?;
    let mut profile = Profile::open(&root)?;
    let catalog = |bytes: &[u8]| {
        let file = Entry {
            id: FileId::new(2),
            parent: FileId::ROOT,
            name: "film".into(),
            directory: false,
            version: Some(Version::of(bytes)),
        };
        Catalog::new(7, [file])?.with_complete_trees(&[FileId::ROOT])
    };
    let old = catalog(b"old")?;
    let config = format!(
        "{initial}[folders.7.pairs.films]\nlocal = {local:?}\nremote = 0\nmode = 'download'\n"
    );
    let token = profile.preview(&old, 1, config)?.token.clone();
    profile.apply(&old, &token, |_| Ok(()))?;
    let source = Source::new(old, Default::default())?;
    let mut next = Next::Download(2);
    let Some(Started::Fetch(fetch)) = begin(&mut profile, 7, "films", &mut next, &source)? else {
        panic!("expected a fetch");
    };
    let fetched = fetch.run(|| false, |_, _, stage| stage.write_all(b"old"));
    profile.finish_fetch(fetched, profile.now(), |_| Ok(()))?;
    let Next::Resume(request) = next else {
        panic!("expected a download request");
    };
    assert!(publish(
        &mut profile,
        7,
        &request,
        &source,
        || false,
        |_| Ok(())
    )?);
    let new = catalog(b"new")?;
    let source = Source::new(new.clone(), Default::default())?;
    let request = profile
        .request_download(&source, "films", 2, |_| Ok(()))?
        .unwrap();
    profile.cancel(7, &request, || Ok(source.clone()), |_| Ok(()))?;
    let mut downloads = Downloads::new(Some(Schedule::SHIPPED));
    downloads.reload(&mut profile, 7)?;
    let pair = downloads.pairs.get_mut("films").unwrap();
    pair.source = Some(source);
    pair.check = Instant::now() + SHORT;
    pair.survey_until_complete("films", &mut profile);
    assert!(pair.next.is_empty());
    let mut snapshot = super::glance(&profile, Some(&new), None, None)?;
    let warning = downloads.show(&profile, &mut snapshot);
    let shown = &snapshot.folders.unwrap().pairs[0];
    let files = shown.files.unwrap();
    assert_eq!(
        (files.total, files.here, files.blocked, files.deleted),
        (1, 0, 1, 0)
    );
    assert_eq!(shown.state, Some(sync_client::State::UpToDateWithProblems));
    assert!(warning.unwrap().contains("folders restore films 2"));
    Ok(())
}

#[test]
fn a_cancelled_download_waits_until_the_next_survey() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut profile = Profile::open(dir.path())?;
    let runtime = Runtime::new()?;
    let mut downloads = Downloads::new(None);
    downloads.current = Some((7, 1));
    downloads.pairs.insert("films".into(), Pair::new(films()));
    let handle = downloads
        .workers
        .spawn_on(std::future::pending(), runtime.handle());
    let worker = Worker {
        transfer: Some(Transfer {
            cancel_token: None,
            received: Arc::default(),
            total: 1,
        }),
        cancelling: None,
        pair: "films".into(),
        settings: films(),
        request: "request".into(),
        file: 5,
        cancel: watch::Sender::new(true),
    };
    downloads.running.insert(handle.id(), worker);
    handle.abort();
    let ended = runtime.block_on(downloads.workers.join_next_with_id());
    downloads.settle(&mut profile, ended.expect("a worker"), |_| unreachable!())?;
    let pair = &downloads.pairs["films"];
    assert!(pair.survey.is_some());
    let shown = downloads.progress("films", pair);
    assert_eq!((shown.running, shown.waiting), (0, 1));
    Ok(())
}

#[test]
fn a_new_request_keeps_the_wait_after_earlier_failures() {
    let mut pair = Pair::new(films());
    let (file, request) = (Next::Download(5), Next::Resume("request".into()));
    let failed = Backoff {
        failures: 3,
        ..Backoff::default()
    };
    pair.later.insert(file.clone(), failed);
    pair.aside.insert(file.clone());
    pair.requested(&file, &request);
    assert!(pair.aside.is_empty());
    assert_eq!(pair.later.keys().collect::<Vec<_>>(), [&request]);
    let later = pair.later.get_mut(&request).expect("a wait");
    later.fail(LONGEST);
    let wait = remaining(later.until.expect("a wait"));
    assert!(wait > Duration::from_secs(7) && wait <= Duration::from_secs(8));
}

#[test]
fn a_folder_returning_before_the_problem_list_keeps_the_open_reason() -> io::Result<()> {
    use std::fs;

    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let root = base.join("profile");
    let local = base.join("late-open");
    fs::create_dir(&root)?;
    fs::create_dir(&local)?;
    let initial = "download_limit_kib = 100\n";
    fs::write(root.join("config.toml"), initial)?;
    let mut profile = Profile::open(&root)?;
    let catalog = super::folders::fixture()?;
    let config = format!(
        "{initial}[folders.7.pairs.films]\nlocal = {local:?}\nremote = 1\nmode = 'download'\n"
    );
    let token = profile.preview(&catalog, 1, config)?.token.clone();
    profile.apply(&catalog, &token, |_| Ok(()))?;
    let mut downloads = Downloads::new(Some(Schedule::SHIPPED));
    downloads.reload(&mut profile, 7)?;
    folders::before_open(|path| {
        if path.ends_with("late-open") {
            while path.with_extension("held").exists() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });
    let held = local.with_extension("held");
    fs::write(&held, "")?;
    let snapshot = super::glance(&profile, Some(&catalog), None, None)?;
    fs::remove_file(held)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Err(error) = folders::access(&local) {
        assert!(is_waiting(&error) && Instant::now() < deadline, "{error}");
        std::thread::sleep(Duration::from_millis(5));
    }
    let problems = downloads.urgent(&profile, &snapshot);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].reason, Reason::Unreadable, "{problems:?}");
    assert!(problems[0].text.contains(sync_client::NOT_OPEN));
    let fresh = super::glance(&profile, Some(&catalog), None, None)?;
    assert!(downloads.urgent(&profile, &fresh).is_empty());
    fs::rename(&local, base.join("away"))?;
    let missing = super::glance(&profile, Some(&catalog), None, None)?;
    assert_eq!(
        downloads.urgent(&profile, &missing)[0].reason,
        Reason::FolderMissing
    );
    Ok(())
}

#[test]
fn a_comparison_retry_waits_only_for_changes_to_known_items() -> io::Result<()> {
    let mut pair = Pair::new(films());
    let now = pair.check;
    let catalog = folders::Catalog::new(7, [])?;
    pair.source = Some(Source::new(catalog, BTreeMap::new())?);
    pair.checked(now, now, Schedule::SHIPPED, true);
    pair.pause("films", "compare", &io::ErrorKind::NotFound.into());
    let retry = pair.survey.unwrap();
    let hints = Hints::default();
    hints.post_batch(&[r#"{"type":"file_update","value":{"id":42}}"#]);
    assert_eq!(pair.next_survey(Some(&hints)), Some(retry));
    hints.post_batch(&[r#"{"type":"file_update","value":{"id":1}}"#]);
    assert_eq!(pair.next_survey(Some(&hints)), None);
    hints.take();
    pair.hint.note_files(retry, None, [1].into());
    assert_eq!(pair.next_survey(None), None);
    pair.checked(retry, retry, Schedule::SHIPPED, true);
    assert_eq!(pair.next_survey(None), Some(retry));
    Ok(())
}

#[test]
fn a_listed_file_with_a_pending_update_leaves_other_files_a_retry() -> io::Result<()> {
    use folders::{Catalog, Entry, FileId};

    let mut pair = Pair::new(folders::Pair {
        remote: 0,
        ..films()
    });
    let file = Entry {
        id: FileId::new(2),
        parent: FileId::ROOT,
        name: "film".into(),
        directory: false,
        version: None,
    };
    let catalog = Catalog::new(7, [file])?.with_complete_trees(&[FileId::ROOT])?;
    pair.source = Some(Source::new(catalog, BTreeMap::new())?);
    let start = pair.check;
    let schedule = Schedule::SHIPPED;
    pair.checked(start, start, schedule, true);
    pair.pause("films", "compare", &io::ErrorKind::NotFound.into());
    let retry = pair.surveys.until.unwrap();
    for id in 10..20 {
        pair.hint.note_files(start, None, [id].into());
        assert_eq!(pair.next_survey(None), Some(retry));
    }
    pair.hint.note_files(start, None, [2].into());
    assert!(pair.affected(2, None));
    assert_eq!(pair.next_survey(None), Some(retry));
    pair.checked(start, retry, schedule, true);
    assert!(!pair.affected(2, None));
    assert_eq!(pair.next_survey(None), Some(retry));
    pair.hint.note(retry, None);
    assert_eq!(pair.next_survey(None), None);
    Ok(())
}

#[test]
fn a_failed_folder_view_still_acknowledges_a_saved_cancellation() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut profile, source) = two_pairs(&dir.path().canonicalize()?)?;
    let downloads = Downloads::new(Some(Schedule::SHIPPED));
    let mut state = super::glance(&profile, None, None, None)?;
    state.account = Some(7);
    let before = state.cursor;
    profile.cancel_queued_download(&source, "films", 11)?;
    let failed = || Err(io::Error::other("cannot read folders"));
    let reply = downloads.cancel_reply(&profile, state.clone(), failed());
    assert_eq!(reply.account, Some(7));
    assert!(reply.cursor > before);
    assert_eq!(reply.cursor, profile.runtime()?.0);
    assert!(reply.folders.is_none());
    let warning = reply.warning.unwrap();
    assert!(warning.contains("Download cancelled"));
    assert!(warning.contains("cannot read folders"));
    let db = rusqlite::Connection::open(dir.path().join("profile/runtime.sqlite")).unwrap();
    db.execute_batch("BEGIN EXCLUSIVE").unwrap();
    assert!(profile.runtime().is_err());
    let reply = downloads.cancel_reply(&profile, state, failed());
    db.execute_batch("COMMIT").unwrap();
    assert_eq!(reply.account, Some(7));
    assert_eq!(reply.cursor, before);
    assert!(reply.folders.is_none());
    assert!(reply.warning.unwrap().contains("Download cancelled"));
    Ok(())
}

#[test]
fn changing_the_limit_while_a_worker_stops_keeps_its_cancellation() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let (mut profile, source) = two_pairs(&base)?;
    let mut downloads = Downloads::new(Some(Schedule::SHIPPED));
    downloads.reload(&mut profile, 7)?;
    let pair = downloads.pairs.get_mut("films").unwrap();
    pair.source = Some(source.clone());
    let mut next = Next::Download(11);
    let Some(Started::Fetch(fetch)) = begin(&mut profile, 7, "films", &mut next, &source)? else {
        panic!("expected a fetch");
    };
    let worker = Worker {
        transfer: Some(Transfer {
            cancel_token: None,
            received: Arc::default(),
            total: 0,
        }),
        cancelling: None,
        pair: "films".into(),
        settings: pair.settings.clone(),
        request: fetch.operation().id.clone(),
        file: 11,
        cancel: watch::Sender::new(true),
    };
    let revision = profile.current()?.0;
    profile.set_limit(revision, 128, |_| Ok(()))?;
    assert_ne!(profile.current()?.0, revision);
    downloads.reload(&mut profile, 7)?;
    let fetched = fetch.run(|| true, |_, _, _| Ok(()));
    let _ = profile.finish_fetch(fetched, profile.now(), |_| Ok(()));
    assert!(downloads.finish_cancel(&mut profile, 8, &worker).is_err());
    downloads.finish_cancel(&mut profile, 7, &worker)?;
    assert!(matches!(
        profile.operation(7, &worker.request)?.outcome,
        sync_core::profile::Outcome::Cancelled
    ));
    let pair = downloads.pairs.get_mut("films").unwrap();
    pair.survey_until_complete("films", &mut profile);
    assert!(pair.next.is_empty());
    Ok(())
}

#[test]
fn cancelling_after_a_failed_listing_does_not_reuse_the_old_catalog() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let (mut profile, source) = two_pairs(&base)?;
    let mut downloads = Downloads::new(Some(Schedule::SHIPPED));
    downloads.reload(&mut profile, 7)?;
    let pair = downloads.pairs.get_mut("films").unwrap();
    let request = profile
        .request_download(&source, "films", 11, |_| Ok(()))?
        .unwrap();
    pair.source = Some(source);
    pair.plan = Plan::NeedsListing;
    cancel_request(&mut profile, 7, pair, &request)?;
    assert!(pair.next_survey(None).is_none());
    assert!(!pair.fresh());
    Ok(())
}

#[test]
fn a_failed_listing_blocks_an_already_queued_survey_and_its_wakeup() {
    let mut downloads = Downloads::new(Some(Schedule::SHIPPED));
    let now = Instant::now();
    let retry = now + SHORT;
    let mut failed = Pair::new(films());
    failed.check = now;
    failed.checks.failures = 1;
    failed.checks.until = Some(retry);
    failed.survey = Some(now);
    failed.next.push_back(Next::Download(11));
    downloads.pairs.insert("films".into(), failed);
    assert!(downloads.due_survey(now).is_none());
    assert_eq!(downloads.next_wake(), Some(retry));
    assert_eq!(downloads.next_pair(), None);

    let mut other = Pair::new(folders::Pair {
        remote: 2,
        local: "/shows".into(),
        ..films()
    });
    other.check = retry + SHORT;
    other.local = other.check;
    other.survey = Some(now);
    other.plan = Plan::Ready;
    other.next.push_back(Next::Download(12));
    downloads.pairs.insert("shows".into(), other);
    downloads.last = "shows".into();
    assert_eq!(downloads.next_pair(), Some("shows"));
    let (name, pair) = downloads.due_survey(now).unwrap();
    assert_eq!(name, "shows");
    pair.survey = None;
    assert_eq!(downloads.next_wake(), Some(retry));
    assert!(downloads.due_survey(retry).is_none());
    assert_eq!(downloads.next_pair(), Some("shows"));
    downloads.pairs.get_mut("shows").unwrap().check = now;
    downloads.quiet = retry;
    assert_eq!(downloads.next_pair(), Some("shows"));
    downloads.retry("shows");
    assert_eq!(downloads.next_pair(), None);
}

#[cfg(test)]
pub(super) fn exercise_root_placement(
    owner: &mut Owner,
    child: &str,
    root: &str,
) -> io::Result<()> {
    use folders::{Catalog, Entry, FileId};

    let hints = owner.hints().unwrap().clone();
    let tree = |outer, above: &str| {
        let entries = [
            (outer, 0, "Library"),
            (7, outer, above),
            (1, 7, "Films"),
            (4, 1, "More"),
            (6, 1, "known"),
        ]
        .map(|(id, parent, name)| Entry {
            id: FileId::new(id),
            parent: FileId::new(parent),
            name: name.into(),
            directory: id != 6,
            version: None,
        });
        Catalog::new(7, entries)
    };
    let setup = |above: &str| -> io::Result<Downloads> {
        let catalog = tree(9, above)?.with_complete_trees(&[FileId::new(1)])?;
        let mut pair = Pair::new(films());
        pair.source = Some(Source::new(catalog, BTreeMap::new())?);
        let mut downloads = Downloads::new(Some(Schedule::SHIPPED));
        downloads.pairs.insert("films".into(), pair);
        Ok(downloads)
    };
    for above in ["Above", "A/B", "A\nB"] {
        let mut downloads = setup(above)?;
        hints.post_batch(&[child, root]);
        downloads.hear(owner);
        let pair = &downloads.pairs["films"];
        assert_eq!(pair.hint.parents, (above == "Above").then(|| [1].into()));
        assert!(pair.affected(6, None));
        if let Some(parents) = &pair.hint.parents {
            let before = &pair.source.as_ref().unwrap().catalog;
            let same = before.replace_children(1, parents, tree(9, "Above")?);
            let renamed = before.replace_children(1, parents, tree(9, "Other")?);
            let replaced = before.replace_children(1, parents, tree(10, "Above")?);
            assert!(same.is_some());
            assert!(renamed.is_none());
            assert!(replaced.is_none());
        }
    }
    for [first, last] in [[child, root], [root, child]] {
        let mut downloads = setup("Above")?;
        hints.post_batch(&[first]);
        downloads.hear(owner);
        assert_eq!(
            downloads.pairs["films"].hint.parents.is_none(),
            first == root
        );
        hints.post_batch(&[last]);
        downloads.hear(owner);
        let pair = &downloads.pairs["films"];
        assert!(pair.hint.parents.is_none());
        assert!(pair.affected(6, None));
    }
    let mut downloads = setup("Above")?;
    hints.post_batch(&[
        root,
        r#"{"type":"file_move","value":{"id":6,"old_parent_id":1,"parent_id":4}}"#,
    ]);
    downloads.hear(owner);
    let hint = &downloads.pairs["films"].hint;
    assert_eq!(hint.parents, Some([1, 4].into()));
    assert_eq!(hint.confirm, [6].into());

    let mut downloads = setup("Above")?;
    downloads.pairs.insert(
        "shows".into(),
        Pair::new(folders::Pair {
            remote: 8,
            ..films()
        }),
    );
    hints.post_batch(&[child, root]);
    downloads.hear(owner);
    assert!(downloads.pairs.values().all(|p| p.hint.parents.is_none()));
    Ok(())
}

#[cfg(test)]
pub(super) fn exercise_batch(
    owner: &mut Owner,
    profile: &mut Profile,
    runtime: &Runtime,
    inbox: &Inbox,
    parent: u64,
    second: [Option<u64>; 2],
    post: impl FnOnce(&mut dyn FnMut()),
) -> io::Result<()> {
    let mut downloads = Downloads::new(Some(Schedule::SHIPPED));
    assert_eq!(downloads.step(owner, profile, runtime, inbox)?, NOW);
    let pair = &downloads.pairs["films"];
    assert!(!pair.source.as_ref().unwrap().catalog.holds(5));
    assert_eq!(
        pair.source.as_ref().unwrap().catalog.file_parent(6),
        second[0]
    );
    downloads.quiet = Instant::now();
    post(&mut || downloads.hear(owner));
    downloads.hear(owner);
    let pair = &downloads.pairs["films"];
    if pair.settings.remote == 1 {
        assert!(pair.affected(4, None), "root must hold descendants");
    }
    assert_eq!(downloads.step(owner, profile, runtime, inbox)?, NOW);
    let pair = &downloads.pairs["films"];
    assert!(pair.fresh());
    assert_eq!(pair.hint.reasons, 0);
    let catalog = &pair.source.as_ref().unwrap().catalog;
    assert_eq!(catalog.file_parent(5), Some(parent));
    assert_eq!(catalog.file_parent(6), second[1]);
    Ok(())
}

#[cfg(test)]
pub(super) fn exercise_hint(
    owner: &mut Owner,
    profile: &mut Profile,
    runtime: &Runtime,
    inbox: &Inbox,
    during: bool,
    post: impl Fn(),
) -> io::Result<()> {
    let mut downloads = Downloads::new(Some(Schedule::SHIPPED));
    assert_eq!(downloads.step(owner, profile, runtime, inbox)?, NOW);
    let pair = downloads.pairs.get_mut("films").unwrap();
    let full = pair.check;
    let first = pair.settings.local.join("first");
    if during {
        downloads.quiet = Instant::now();
        post();
    } else {
        pair.hint.note(Instant::now(), None);
        pair.hint.checked(Instant::now(), Duration::ZERO, SHORT);
    }
    downloads.compare_until_complete("films", Instant::now(), owner, profile, runtime)?;
    assert_eq!(downloads.step(owner, profile, runtime, inbox)?, NOW);
    let worker = downloads.running.values().next().expect("a start");
    let request = worker.request.clone();
    let ended = runtime.block_on(async {
        tokio::time::timeout(SHORT, downloads.workers.join_next_with_id()).await
    })?;
    downloads.ended.push_back(ended.unwrap());
    post();
    assert_eq!(downloads.step(owner, profile, runtime, inbox)?, NOW);
    assert!(!first.exists());
    assert!(matches!(
        profile.operation(7, &request)?.outcome,
        sync_core::profile::Outcome::Staged(_)
    ));
    let pair = downloads.pairs.get_mut("films").unwrap();
    assert_eq!(pair.check, full);
    if !during {
        assert!(pair.hint.at().unwrap() > Instant::now());
        pair.survey = Some(Instant::now());
        downloads.compare_until_complete("films", Instant::now(), owner, profile, runtime)?;
        let pair = downloads.pairs.get_mut("films").unwrap();
        pair.next.retain(|next| matches!(next, Next::Resume(_)));
        assert_eq!(downloads.start_next(profile, 7, runtime)?, NOW);
        assert!(!first.exists());
    }
    downloads.check("films", Schedule::SHIPPED, owner, profile, runtime, inbox)?;
    assert!(!first.exists());
    post();
    downloads.hear(owner);
    downloads.compare_until_complete("films", Instant::now(), owner, profile, runtime)?;
    assert!(!first.exists(), "a second move invalidated the listing");
    if during {
        assert_eq!(downloads.step(owner, profile, runtime, inbox)?, NOW);
        assert!(!first.exists(), "a resume ignored the second move");
        assert_eq!(downloads.start_next(profile, 7, runtime)?, NOW);
        let ended = runtime.block_on(async {
            tokio::time::timeout(SHORT, downloads.workers.join_next_with_id()).await
        })?;
        downloads.ended.push_back(ended.unwrap());
        post();
        assert_eq!(downloads.step(owner, profile, runtime, inbox)?, NOW);
        assert!(first.with_file_name("second").exists());
        downloads.check("films", Schedule::SHIPPED, owner, profile, runtime, inbox)?;
        downloads.compare_until_complete("films", Instant::now(), owner, profile, runtime)?;
        assert!(!first.exists());
    }
    assert_eq!(downloads.pairs["films"].check, full);
    Ok(())
}

#[cfg(test)]
pub(super) fn exercise_commit(
    owner: &mut Owner,
    profile: &mut Profile,
    runtime: &Runtime,
    inbox: &Inbox,
    replace: bool,
    at: Boundary,
    post: impl Fn(),
) -> io::Result<()> {
    let mut downloads = Downloads::new(Some(Schedule::SHIPPED));
    assert_eq!(downloads.step(owner, profile, runtime, inbox)?, NOW);
    let pair = downloads.pairs.get_mut("films").unwrap();
    let path = pair.settings.local.join("first");
    let stage = |profile: &mut Profile, source: &Source| -> io::Result<String> {
        let request = profile
            .request_download(source, "films", 2, |_| Ok(()))?
            .unwrap();
        let now = profile.now();
        let read = || Ok(source.clone());
        profile.advance(7, &request, Goal::Stage, now, read, |_| Ok(()))?;
        Ok(request)
    };
    let source = |bytes: &[u8]| {
        let catalog = pair.source.as_ref().unwrap().catalog.as_ref().clone();
        Source::new(catalog, [(2, bytes.to_vec())].into())
    };
    if replace {
        let old = source(b"old")?;
        let request = stage(profile, &old)?;
        assert!(publish(profile, 7, &request, &old, || false, |_| Ok(()))?);
    }
    let new = source(b"new")?;
    let request = stage(profile, &new)?;
    pair.source = Some(new.clone());
    let stale = || pair.affected(2, downloads.hints.as_ref());
    let mut heard = false;
    let observe = |step| {
        if step == at {
            post();
            heard = true;
        }
        if at == Boundary::BeforeBackup {
            assert_ne!(step, Boundary::Backup);
        }
        assert_ne!(step, Boundary::Installed);
        Ok(())
    };
    let (result, events) =
        crate::timeline::capture(|| publish(profile, 7, &request, &new, stale, observe));
    assert!(!result?);
    assert_eq!(events, [Point::Batch, Point::Deferred]);
    assert!(heard);
    if replace {
        assert_eq!(std::fs::read(&path)?, b"old");
    } else {
        assert!(!path.exists());
    }
    assert!(matches!(
        profile.operation(7, &request)?.outcome,
        sync_core::profile::Outcome::Verified(_)
    ));
    downloads.hear(owner);
    let pair = downloads.pairs.get_mut("films").unwrap();
    let now = Instant::now();
    pair.checked(now, now, Schedule::SHIPPED, false);
    let stale = || pair.affected(2, downloads.hints.as_ref());
    let (result, events) =
        crate::timeline::capture(|| publish(profile, 7, &request, &new, stale, |_| Ok(())));
    assert!(result?);
    assert_eq!(events, [Point::Installed, Point::CommitReturned]);
    assert_eq!(std::fs::read(path)?, b"new");
    Ok(())
}

#[test]
fn same_named_folders_do_not_share_notifications() -> io::Result<()> {
    use putio_sdk::FileId;
    use sync_core::folders::{Catalog, Entry};

    let entries = [(1, 0), (2, 0), (3, 1)].map(|(id, parent)| Entry {
        id: FileId::new(id),
        parent: FileId::new(parent),
        name: "same".into(),
        directory: id != 3,
        version: None,
    });
    let catalog = Catalog::new(7, entries)?;
    assert_eq!(catalog.display_path(1), catalog.display_path(2));
    let mut pair = Pair::new(films());
    pair.source = Some(Source::new(catalog, [(3, vec![])].into())?);
    pair.hint.note_files(Instant::now(), None, [2].into());
    assert!(!pair.affected(3, None));
    pair.hint.note_files(Instant::now(), None, [1].into());
    assert!(pair.affected(3, None));
    Ok(())
}

#[cfg(test)]
pub(super) enum Noise {
    Sibling,
    Move,
    Outside,
}

#[cfg(test)]
const PAIRS: [(&str, u64); 2] = [("films", 10), ("shows", 20)];

#[cfg(test)]
fn two_pairs(base: &std::path::Path) -> io::Result<(Profile, Source)> {
    use putio_sdk::FileId;
    use sync_core::folders::{Catalog, Entry};

    let root = base.join("profile");
    std::fs::create_dir(&root)?;
    let mut profile = Profile::open(&root)?;
    let (revision, limit) = profile.current()?;
    let mut config = format!("download_limit_kib = {limit}\n");
    let mut entries = Vec::new();
    for (name, remote) in PAIRS {
        let local = base.join(name);
        std::fs::create_dir(&local)?;
        config.push_str(&format!(
            "[folders.7.pairs.{name}]\nlocal = {local:?}\nremote = {remote}\nmode = 'download'\n"
        ));
        entries.push(Entry {
            id: FileId::new(remote),
            parent: FileId::ROOT,
            name: name.into(),
            directory: true,
            version: None,
        });
        entries.push(Entry {
            id: FileId::new(remote + 1),
            parent: FileId::new(remote),
            name: "first".into(),
            directory: false,
            version: None,
        });
    }
    let roots = PAIRS.map(|(_, id)| FileId::new(id));
    let catalog = Catalog::new(7, entries)?.with_complete_trees(&roots)?;
    let source = Source::new(catalog, [(11, vec![]), (21, vec![])].into())?;
    let token = profile
        .preview(&source.catalog, revision, config)?
        .token
        .clone();
    profile.apply(&source.catalog, &token, |_| Ok(()))?;
    Ok((profile, source))
}

#[test]
fn recent_activity_survives_settings_changes_only_for_the_same_pair() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let (mut profile, source) = two_pairs(&base)?;
    let mut downloads = Downloads::new(Some(Schedule::SHIPPED));
    downloads.reload(&mut profile, 7)?;
    for (name, remote) in PAIRS {
        let pair = downloads.pairs.get_mut(name).unwrap();
        pair.source = Some(source.clone());
        let mut tally = Tally::default();
        tally.missing.insert(remote + 1, "first".into());
        pair.tally = Some(tally);
        pair.arrived(remote + 1, name, &mut downloads.recent);
    }
    let activity = |downloads: &Downloads, profile: &Profile| -> io::Result<_> {
        let view = super::glance(profile, Some(&source.catalog), None, None)?;
        Ok(downloads.activity(profile, &view.folders.unwrap()))
    };
    let before = activity(&downloads, &profile)?;
    assert_eq!(before.len(), 2);
    let (revision, limit) = profile.current()?;
    profile.set_limit(revision, if limit == 100 { 200 } else { 100 }, |_| Ok(()))?;
    downloads.reload(&mut profile, 7)?;
    assert_eq!(activity(&downloads, &profile)?, before);

    profile.pause(&source.catalog, profile.current()?.0, "films", true)?;
    downloads.reload(&mut profile, 7)?;
    assert_eq!(activity(&downloads, &profile)?, &before[..1]);
    assert_eq!(downloads.recent.len(), 1);
    assert_eq!(downloads.recent[0].pair, "shows");

    let config = format!(
        "download_limit_kib = {}\n[folders.7.pairs.shows]\nlocal = {:?}\nremote = 10\nmode = 'download'\n",
        profile.current()?.1,
        base.join("shows")
    );
    let token = profile
        .preview(&source.catalog, profile.current()?.0, config)?
        .token
        .clone();
    profile.apply(&source.catalog, &token, |_| Ok(()))?;
    downloads.reload(&mut profile, 7)?;
    assert!(downloads.recent.is_empty());
    Ok(())
}

#[cfg(test)]
pub(super) fn exercise_pairs(
    owner: &mut Owner,
    profile: &mut Profile,
    runtime: &Runtime,
    inbox: &Inbox,
    noise: Noise,
    post: impl Fn(u64, u64),
) -> io::Result<()> {
    let schedule = Schedule::SHIPPED;
    let mut initial = Downloads::new(Some(schedule));
    assert_eq!(initial.step(owner, profile, runtime, inbox)?, NOW);
    let mut downloads = Downloads::new(Some(schedule));
    downloads.route = initial.route;
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let (mut profile, source) = two_pairs(&base)?;
    let pairs = PAIRS;
    downloads.reload(&mut profile, 7)?;
    for (name, _) in pairs {
        let pair = downloads.pairs.get_mut(name).unwrap();
        pair.source = Some(source.clone());
        let now = Instant::now();
        pair.checked(now, now, schedule, false);
        pair.survey_until_complete(name, &mut profile);
        assert_eq!(downloads.start_next(&mut profile, 7, runtime)?, NOW);
    }
    let moving = matches!(noise, Noise::Move);
    if !moving {
        post(10, 0);
        post(20, 0);
    }
    downloads.hear(owner);
    for _ in pairs {
        let ended = runtime.block_on(async {
            tokio::time::timeout(SHORT, downloads.workers.join_next_with_id()).await
        })?;
        downloads.settle(&mut profile, ended.unwrap(), |p| owner.glance(p))?;
    }
    let mut view = super::glance(&profile, Some(&source.catalog), None, None)?;
    view.account = Some(7);
    downloads.show(&profile, &mut view);
    let rows = view.folders.unwrap().activity;
    if moving {
        assert_eq!(
            rows,
            [ActivityFile {
                cancel: None,
                pair: "shows".into(),
                path: "first".into(),
                state: ActivityState::Downloaded,
            }]
        );
    } else {
        assert!(rows.is_empty());
    }
    for (name, pair) in &mut downloads.pairs {
        if moving && name == "shows" {
            assert!(base.join(name).join("first").exists());
            continue;
        }
        assert!(!base.join(name).join("first").exists());
        pair.survey_until_complete(name, &mut profile);
        assert!(matches!(pair.next.front(), Some(Next::Resume(_))));
    }
    if moving {
        assert_eq!(downloads.start_next(&mut profile, 7, runtime)?, NOW);
        assert!(downloads.running.is_empty());
        assert_eq!(downloads.pairs["films"].aside.len(), 1);
        assert!(!base.join("films/first").exists(), "stale resume");
        return Ok(());
    }
    downloads.last = "films".into();
    downloads.quiet = Instant::now() + SHORT;
    let took = Duration::from_secs(5);
    let mut now = Instant::now();
    let mut next = now + Events::SHIPPED.settle;
    let mut outside = 100;
    for (name, remote) in pairs.into_iter().cycle().take(3) {
        let pair = downloads.pairs.get_mut(name).unwrap();
        let start = now;
        now += took;
        while next <= now {
            if matches!(noise, Noise::Outside) {
                post(outside, 99);
                outside += 1;
            } else {
                post(remote + 2, remote);
            }
            next += Events::SHIPPED.settle;
        }
        pair.checked(start, now, schedule, false);
        downloads.hear(owner);
        if matches!(noise, Noise::Outside) {
            assert!(downloads.pairs.values().all(|p| p.hint.parents.is_none()));
        }
        downloads.compare_until_complete(name, now, owner, &mut profile, runtime)?;
        if downloads.surveyed {
            assert_eq!(downloads.step(owner, &mut profile, runtime, inbox)?, NOW);
        }
    }
    for (name, _) in pairs {
        assert!(base.join(name).join("first").exists(), "{name} starved");
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn exercise_failed_cleanup(
    owner: &mut Owner,
    profile: &mut Profile,
    runtime: &Runtime,
    inbox: &Inbox,
    root: &std::path::Path,
    command: sync_client::Command,
) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    use std::sync::{Mutex, mpsc};

    let mut downloads = Downloads::new(Some(Schedule::SHIPPED));
    assert_eq!(downloads.step(owner, profile, runtime, inbox)?, NOW);
    // Force the walk to yield before the worker exists. Other tests share the read hook.
    static WALK: Mutex<Option<(u64, u64, mpsc::Receiver<()>)>> = Mutex::new(None);
    let (resume, wait) = mpsc::channel();
    if matches!(command, sync_client::Command::Stop) {
        let dir = downloads.pairs["films"].settings.local.metadata()?;
        *WALK.lock().unwrap() = Some((dir.dev(), dir.ino(), wait));
        folders::before_read(|file| {
            let mut walk = WALK.lock().unwrap();
            if let Some((dev, ino, _)) = walk.as_ref()
                && file
                    .metadata()
                    .is_ok_and(|m| (m.dev(), m.ino()) == (*dev, *ino))
            {
                let (_, _, wait) = walk.take().unwrap();
                drop(walk);
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        });
    }
    let (started, active) = mpsc::channel();
    let (release, held) = mpsc::channel();
    downloads.before_fetch = Some(Box::new(move || {
        started.send(()).unwrap();
        let _ = held.recv_timeout(Duration::from_secs(10));
    }));
    let deadline = Instant::now() + Duration::from_secs(5);
    assert!(downloads.compare_next(owner, Instant::now(), profile, 7, runtime)?);
    if matches!(command, sync_client::Command::Stop) {
        assert!(downloads.pairs["films"].scan.pending());
        resume.send(()).unwrap();
    }
    downloads.finish_scan("films", deadline, owner, profile, runtime)?;
    assert_eq!(downloads.start_next(profile, 7, runtime)?, NOW);
    active
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .unwrap();
    let worker = downloads.running.values().next().unwrap();
    let cancel = worker.cancel.subscribe();
    let db = rusqlite::Connection::open(root.join("runtime.sqlite")).unwrap();
    for retry in [true, false] {
        db.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let failed = downloads.drop_orphans(profile, 7).unwrap_err();
        assert!(failed.to_string().contains("locked"), "{failed}");
        assert!(downloads.reload(profile, 7).is_err());
        db.execute_batch("COMMIT").unwrap();
        if retry {
            downloads.reload(profile, 7)?;
        }
        assert!(!*cancel.borrow());
    }
    runtime.block_on(owner.dispatch(profile, root, command))?;
    downloads.step(owner, profile, runtime, inbox)?;
    assert!(*cancel.borrow(), "the active download escaped cancellation");
    release.send(()).unwrap();
    Ok(())
}

#[cfg(test)]
pub(super) fn exercise_queued_download(
    owner: &mut Owner,
    profile: &mut Profile,
    runtime: &Runtime,
    inbox: &Inbox,
    late: bool,
) -> io::Result<()> {
    let schedule = Schedule {
        at_once: 1,
        ..Schedule::SHIPPED
    };
    let mut downloads = Downloads::new(Some(schedule));
    assert_eq!(downloads.step(owner, profile, runtime, inbox)?, NOW);
    let pair = downloads.pairs.get_mut("films").unwrap();
    let deadline = Instant::now();
    let before = deadline - Duration::from_nanos(1);
    pair.check = deadline;
    // Even if the walk yields, the completing turn must start before the
    // listing deadline and observe it crossed only after comparison.
    loop {
        downloads.pairs.get_mut("films").unwrap().survey = Some(before);
        assert!(downloads.compare_next(owner, before, profile, 7, runtime)?);
        if !downloads.pairs["films"].wait_for_scan(deadline + SHORT) {
            break;
        }
    }
    assert_eq!(downloads.pairs["films"].check, deadline);
    assert!(!downloads.has_slot());
    let mut view = owner.glance(profile)?;
    downloads.show(profile, &mut view);
    assert_eq!(
        view.folders.as_ref().unwrap().activity,
        [
            ActivityFile {
                cancel: downloads
                    .running
                    .values()
                    .next()
                    .unwrap()
                    .transfer
                    .as_ref()
                    .unwrap()
                    .cancel_token
                    .clone(),
                pair: "films".into(),
                path: "first".into(),
                state: ActivityState::Downloading {
                    received: 0,
                    total: 0
                },
            },
            ActivityFile {
                cancel: Some(format!(
                    "queued:{}:{}",
                    downloads.pairs["films"].queue_id.unwrap(),
                    match downloads.pairs["films"].next.front().unwrap() {
                        Next::Download(id) => *id,
                        _ => unreachable!(),
                    }
                )),
                pair: "films".into(),
                path: "second".into(),
                state: ActivityState::Waiting { total: 0 },
            },
        ]
    );
    view.account = Some(8);
    downloads.show(profile, &mut view);
    assert!(view.folders.unwrap().activity.is_empty());
    let request = downloads.running.values().next().unwrap().request.clone();
    let pair = downloads.pairs.get_mut("films").unwrap();
    assert_eq!(pair.next.len(), 1);
    let queued = pair.next.clone();
    let now = Instant::now();
    pair.survey = Some(now);
    pair.check = now;
    downloads.check("films", schedule, owner, profile, runtime, inbox)?;
    let pair = &downloads.pairs["films"];
    assert_eq!(pair.checks.failures, 1);
    assert!(pair.survey.is_some());
    let retry = pair.checks.until.unwrap();
    let finish = |downloads: &mut Downloads, profile: &mut Profile| -> io::Result<()> {
        let ended = runtime.block_on(async {
            tokio::time::timeout(SHORT, downloads.workers.join_next_with_id()).await
        })?;
        downloads.settle(profile, ended.unwrap(), |_| unreachable!())?;
        assert!(downloads.has_slot());
        Ok(())
    };
    if !late {
        finish(&mut downloads, profile)?;
    }
    assert_eq!(downloads.start_next(profile, 7, runtime)?, None);
    assert_eq!(downloads.pairs["films"].next, queued);
    assert_eq!(downloads.next_wake(), Some(retry.max(downloads.quiet)));

    downloads.retry("films");
    downloads.quiet = Instant::now() + SHORT;
    assert_eq!(downloads.start_next(profile, 7, runtime)?, None);
    assert_eq!(downloads.next_wake(), Some(downloads.quiet));
    downloads.quiet = Instant::now();
    downloads.check("films", schedule, owner, profile, runtime, inbox)?;
    assert_eq!(downloads.pairs["films"].checks.failures, 0);
    assert_eq!(downloads.start_next(profile, 7, runtime)?, None);
    let local = downloads.pairs["films"].settings.local.clone();
    let away = local.with_file_name("away");
    std::fs::rename(&local, &away)?;
    let (name, pair) = downloads.due_survey(Instant::now()).unwrap();
    pair.surveys.failures = 5;
    assert_eq!(name, "films");
    assert!(pair.survey_until_complete(name, profile).is_empty());
    let retry = pair.surveys.until.unwrap();
    let full = pair.check;
    for _ in 0..2 {
        let pair = downloads.pairs.get_mut("films").unwrap();
        pair.hint.note(Instant::now(), Some([0].into()));
        assert!(pair.next_check(downloads.quiet) < retry);
        downloads.check("films", schedule, owner, profile, runtime, inbox)?;
        let pair = &downloads.pairs["films"];
        assert!(pair.fresh() && !pair.current_plan());
        assert_eq!(pair.check, full);
        assert_eq!(downloads.next_wake(), Some(retry));
        let before = retry - Duration::from_nanos(1);
        assert!(downloads.due_survey(before).is_none());
        assert!(downloads.due_survey(retry).is_some());
    }
    std::fs::rename(away, &local)?;
    if late {
        finish(&mut downloads, profile)?;
    }
    let pair = &downloads.pairs["films"];
    assert_eq!(pair.surveys.failures, 6);
    assert_eq!(downloads.next_wake(), pair.surveys.until);
    assert_eq!(downloads.start_next(profile, 7, runtime)?, None);
    assert!(matches!(
        profile.operation(7, &request)?.outcome,
        sync_core::profile::Outcome::Staged(_)
    ));
    assert!(!local.join("first").exists());
    let returned = Instant::now();
    if late {
        downloads.retry("films");
        assert!(downloads.due_survey(retry).is_none());
        downloads.check("films", schedule, owner, profile, runtime, inbox)?;
        assert_eq!(downloads.step(owner, profile, runtime, inbox)?, NOW);
        downloads.finish_scan("films", Instant::now() + SHORT, owner, profile, runtime)?;
    } else {
        downloads.wake([local].into(), returned);
        let resume = returned + Duration::from_secs(6);
        assert_eq!(downloads.next_wake(), Some(resume));
        downloads.compare_until_complete("films", resume, owner, profile, runtime)?;
    }
    assert_eq!(downloads.pairs["films"].surveys.failures, 0);
    let next = &downloads.pairs["films"].next;
    assert!(next.contains(&Next::Resume(request)));
    assert!(next.contains(&queued[0]));
    for _ in 0..2 {
        assert_eq!(downloads.step(owner, profile, runtime, inbox)?, NOW);
        if !downloads.has_slot() {
            break;
        }
    }
    let worker = downloads.running.values().next().unwrap();
    assert_eq!(queued.front(), Some(&Next::Download(worker.file)));
    Ok(())
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) enum Relist {
    Success,
    Failure,
    Interrupted,
}

#[cfg(test)]
pub(super) fn exercise_move(
    owner: &mut Owner,
    profile: &mut Profile,
    runtime: &Runtime,
    inbox: &Inbox,
    relist: Relist,
) -> io::Result<()> {
    let schedule = Schedule::SHIPPED;
    let mut downloads = Downloads::new(Some(schedule));
    downloads.reload(profile, 7)?;
    let local = downloads.pairs["films"].settings.local.clone();
    let old = local.join("old");
    let new = local.join("new");
    assert_eq!(std::fs::read(&old)?, b"one");
    let idle = |profile: &Profile| {
        let deadline = Instant::now() + SHORT;
        while profile.reading() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    downloads.check("films", schedule, owner, profile, runtime, inbox)?;
    downloads.compare_until_complete("films", Instant::now(), owner, profile, runtime)?;
    assert!(downloads.pairs["films"].reading);
    idle(profile);
    downloads.pairs.get_mut("films").unwrap().check = Instant::now();
    downloads.check("films", schedule, owner, profile, runtime, inbox)?;
    let pair = downloads.pairs.get_mut("films").unwrap();
    match relist {
        Relist::Success => assert!(pair.fresh()),
        Relist::Failure => assert_eq!(pair.checks.failures, 1),
        Relist::Interrupted => {
            assert!(!pair.fresh());
            assert_eq!(pair.checks.failures, 0);
            assert!(matches!(
                inbox.deferred.borrow().front(),
                Some((sync_client::Command::Stop, _))
            ));
        }
    }
    if !matches!(relist, Relist::Success) {
        pair.checks.until = None;
        downloads.quiet = Instant::now();
        assert_eq!(downloads.step(owner, profile, runtime, inbox)?, NOW);
        assert!(downloads.pairs["films"].fresh());
    }
    assert_eq!(downloads.step(owner, profile, runtime, inbox)?, NOW);
    downloads.finish_scan("films", Instant::now() + SHORT, owner, profile, runtime)?;
    if !matches!(relist, Relist::Success) {
        assert!(
            !profile.has_unresolved_moves() && old.exists() && !new.exists(),
            "used a stale move confirmation"
        );
        assert!(downloads.pairs["films"].reading);
        idle(profile);
        assert_eq!(downloads.step(owner, profile, runtime, inbox)?, NOW);
        downloads.finish_scan("films", Instant::now() + SHORT, owner, profile, runtime)?;
    }
    // A fresh comparison submits the rename. Drive the owner through both replies.
    assert!(profile.unresolved_move(7, "films"));
    let deadline = Instant::now() + SHORT;
    while profile.unresolved_move(7, "films") {
        assert!(Instant::now() < deadline, "move did not settle");
        if let Some(wake) = profile.move_wake() {
            runtime.block_on(async {
                tokio::time::timeout_at(deadline.into(), std::future::poll_fn(|cx| wake.poll(cx)))
                    .await
                    .expect("move worker did not answer");
            });
        }
        downloads.step(owner, profile, runtime, inbox)?;
    }
    assert_eq!(std::fs::read(new)?, b"one");
    Ok(())
}
// Warm run.
