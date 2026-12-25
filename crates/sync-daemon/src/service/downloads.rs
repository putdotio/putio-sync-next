//! Downloads of the normal daemon. The main loop owns the profile and takes one short step at a
//! time. Workers fetch and check bytes, and write only private staged files.

use super::auth::{Owner, Route};
use super::pace::Pace;
use super::{Inbox, attend};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};
use sync_core::filenames::same_text;
use sync_core::folders::{self, Kept, Reason, destination_was_missing};
use sync_core::profile::{Fetched, Goal, Next, Profile, Source, Started};
use tokio::runtime::Runtime;
use tokio::sync::watch;
use tokio::task::{Id, JoinError, JoinSet};

const LONGEST: Duration = Duration::from_secs(900);
/// A check forgets this wait.
const WEEK: Duration = Duration::from_secs(7 * 24 * 3600);
const SHORT: Duration = Duration::from_secs(60);
/// The highest limit that the settings accept.
const FULL: u32 = 1_048_576;

/// When the service downloads.
#[derive(Clone, Copy, Debug)]
pub struct Schedule {
    /// The most files to download at the same time.
    pub at_once: usize,
    /// How often to look for changes on put.io.
    pub every: Duration,
}

impl Schedule {
    /// What the shipped program uses.
    pub const SHIPPED: Self = Self {
        at_once: 4,
        every: Duration::from_secs(900),
    };
}

/// Wait longer after each failure in a row.
#[derive(Default)]
struct Backoff {
    failures: u32,
    until: Option<Instant>,
    /// Why the file waits.
    reason: Option<String>,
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

    fn waits(&self) -> bool {
        self.until.is_some_and(|at| at > Instant::now())
    }
}

struct Pair {
    settings: folders::Pair,
    pace: Pace,
    source: Option<Source>,
    check: Instant,
    checks: Backoff,
    /// Compare the folders again at this time.
    survey: Option<Instant>,
    surveys: Backoff,
    /// Survey again once every existing file has been read.
    reading: bool,
    /// Survey again after each finished file, because interrupted updates come first.
    undoing: bool,
    next: VecDeque<Next>,
    later: BTreeMap<Next, Backoff>,
    /// Files that wait for the user, and why.
    held: BTreeMap<Next, String>,
    /// Files that a later survey offers again.
    aside: BTreeSet<Next>,
    /// The drive has no space for files that miss this many bytes.
    full: Option<u64>,
    space: Backoff,
    trouble: Option<String>,
    /// The first file that does not follow its place on put.io.
    kept: Option<String>,
}

impl Pair {
    fn new(settings: folders::Pair) -> Self {
        Self {
            settings,
            pace: Pace::new(FULL),
            source: None,
            check: Instant::now(),
            checks: Backoff::default(),
            survey: None,
            surveys: Backoff::default(),
            reading: false,
            undoing: false,
            next: VecDeque::new(),
            later: BTreeMap::new(),
            held: BTreeMap::new(),
            aside: BTreeSet::new(),
            full: None,
            space: Backoff::default(),
            trouble: None,
            kept: None,
        }
    }

    /// Whether both settings name the same two folders.
    fn connects(&self, other: &folders::Pair) -> bool {
        self.settings.local == other.local && self.settings.remote == other.remote
    }

    fn trouble(&mut self, action: &str, error: &io::Error) {
        eprintln!("Cannot {action}: {error}");
        self.trouble = Some(format!("Cannot {action}: {error}"));
    }

    fn wanted_check(&self) -> Instant {
        self.checks
            .until
            .map_or(self.check, |at| at.max(self.check))
    }

    fn next_check(&self, quiet: Instant) -> Instant {
        let at = self.wanted_check();
        let first = self.source.is_none() && self.checks.failures == 0;
        if first { at } else { at.max(quiet) }
    }

    /// Try one file again later, after a new look at the folder. Its journal entry can name the
    /// time, or tell that the user must decide.
    fn fail(&mut self, profile: &Profile, account: u64, next: Next, error: &io::Error) {
        let saved = match &next {
            Next::Resume(request) => profile.operation(account, request).ok(),
            Next::Download(_) => None,
        };
        let (name, retry) = saved.map_or((None, None), |op| (Some(op.mapping.local), op.retry));
        let name = name.unwrap_or_else(|| "a file".into());
        let mut wait = None;
        if let Some(retry) = retry {
            let after = retry.automatic_after();
            if after.is_none() {
                let cause = retry.cause();
                let text =
                    format!("{name} waits after three failed attempts. {cause} Run folders retry.");
                eprintln!("{text}");
                self.held.insert(next.clone(), text);
            }
            wait = after.map_or(Some(WEEK), |at| at.duration_since(profile.now()).ok());
        }
        let reason = (!self.held.contains_key(&next))
            .then(|| format!("Cannot download {name}: {error}"))
            .inspect(|text| eprintln!("{text}"));
        let later = self.later.entry(next).or_default();
        later.fail(LONGEST);
        later.reason = reason;
        if let Some(wait) = wait {
            later.until = Some(Instant::now() + wait);
        }
        self.survey = self.survey.into_iter().chain(later.until).min();
        self.recovered();
    }

    /// Set aside every file that needs as much space. The smallest of the others goes next, so
    /// that a second failure ends the round.
    fn no_space(&mut self, profile: &Profile, account: u64, next: Next, error: &io::Error) {
        let Some(source) = &self.source else {
            return;
        };
        let missing = |next: &Next| profile.missing_bytes(source, next).unwrap_or(0);
        let full = missing(&next);
        if full == 0 {
            return self.fail(profile, account, next, error);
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
        self.survey = self.survey.into_iter().chain(self.space.until).min();
        self.trouble("download", error);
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

    /// The folders were never compared, or are compared next.
    fn looks(&self) -> bool {
        self.source.is_none() || self.survey.is_some_and(|at| at <= Instant::now())
    }

    fn recovered(&mut self) {
        if self.full.is_none() && self.checks.failures == 0 {
            self.trouble = None;
        }
    }

    /// Nothing in this folder can continue now, for example without space or without its drive.
    fn pause(&mut self, action: &str, error: &io::Error) {
        self.trouble(action, error);
        self.aside.extend(self.next.drain(..));
        self.surveys.fail(LONGEST);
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

struct Worker {
    received: Arc<AtomicU64>,
    total: u64,
    pair: String,
    settings: folders::Pair,
    request: String,
    cancel: watch::Sender<bool>,
}

pub(super) struct Downloads {
    schedule: Option<Schedule>,
    /// The account and settings revision that `pairs` belongs to.
    current: Option<(u64, u64)>,
    route: Option<Route>,
    pace: Pace,
    pairs: BTreeMap<String, Pair>,
    workers: JoinSet<Fetched>,
    running: HashMap<Id, Worker>,
    ended: VecDeque<Result<(Id, Fetched), JoinError>>,
    offline: Backoff,
    /// Checks wait until downloads had as much time as the last check.
    quiet: Instant,
    /// The pair whose file started last. Others go first.
    last: String,
    /// A survey can be followed by many others. A download may start between two of them.
    surveyed: bool,
}

const LOOKING: &str = "Looking for changes on put.io.";

/// More work is ready.
const NOW: Option<Duration> = Some(Duration::ZERO);

impl Downloads {
    pub(super) fn new(schedule: Option<Schedule>) -> Self {
        Self {
            schedule: schedule.filter(|schedule| schedule.at_once > 0),
            current: None,
            route: None,
            pace: Pace::new(FULL),
            pairs: BTreeMap::new(),
            workers: JoinSet::new(),
            running: HashMap::new(),
            ended: VecDeque::new(),
            offline: Backoff::default(),
            quiet: Instant::now(),
            last: String::new(),
            surveyed: false,
        }
    }

    pub(super) fn warning(&self, profile: &Profile) -> Option<String> {
        let now = SystemTime::now();
        let limit = profile.deadlines().media(now).ok().flatten();
        let limit = limit.and_then(|at| at.duration_since(now).ok());
        if let Some(wait) = limit.filter(|_| !self.pairs.is_empty()) {
            let minutes = wait.as_secs().div_ceil(60).max(1);
            return Some(format!(
                "Downloads wait. put.io asked for a pause of {minutes} min."
            ));
        }
        if self.offline.failures > 0 {
            return Some("Downloads wait. put.io does not answer.".into());
        }
        let mut found = self.pairs.iter().filter_map(|(name, pair)| {
            let mut waiting = pair
                .later
                .iter()
                .filter(|(next, _)| !self.runs(next))
                .filter_map(|(_, later)| later.reason.as_ref());
            let file = waiting.next().or(pair.held.values().next());
            let trouble = pair.trouble.as_ref().or(file)?;
            Some(format!("{name}: {trouble}"))
        });
        let kept = || self.pairs.values().find_map(|pair| pair.kept.clone());
        found.next().or_else(kept).or_else(|| {
            let (account, _) = self.current?;
            let edited = profile.edited_versions(account).next()?;
            Some(format!(
                "{}: A program edited the old version of {} after an update, so Sync keeps it as {} until you move or delete it.",
                edited.pair,
                edited.path.display(),
                edited.copy.display()
            ))
        })
    }

    fn runs(&self, next: &Next) -> bool {
        let mut workers = self.running.values();
        matches!(next, Next::Resume(id) if workers.any(|worker| worker.request == *id))
    }

    /// Add what each folder pair downloads.
    pub(super) fn show(&self, snapshot: &mut sync_client::Snapshot) {
        let Some(folders) = snapshot.folders.as_mut().filter(|_| !snapshot.stopped) else {
            return;
        };
        for shown in folders.pairs.iter_mut().filter(|shown| !shown.paused) {
            let pair = self.pair(folders.account, shown);
            shown.downloads = pair.and_then(|pair| self.progress(&shown.name, pair));
        }
    }

    fn pair(&self, account: u64, shown: &sync_client::Pair) -> Option<&Pair> {
        self.current.filter(|(current, _)| *current == account)?;
        self.pairs.get(&shown.name).filter(|pair| {
            pair.settings.local == shown.local && pair.settings.remote == shown.remote
        })
    }

    /// Say that Sync does not know yet what has to arrive.
    pub(super) fn looking(&self, snapshot: &sync_client::Snapshot) -> Option<String> {
        self.schedule?;
        let folders = snapshot.folders.as_ref()?;
        let loaded = self.current == Some((folders.account, snapshot.revision));
        let mut pairs = folders.pairs.iter().filter(|shown| !shown.paused);
        let looking = pairs.any(|shown| {
            let unknown = !loaded && shown.mode == sync_client::Mode::Download;
            let pair = self.pair(folders.account, shown);
            pair.map_or(unknown, Pair::looks)
        });
        looking.then(|| LOOKING.into())
    }

    fn progress(&self, name: &str, pair: &Pair) -> Option<sync_client::Downloads> {
        let mut found = sync_client::Downloads::default();
        let waiting = pair.next.iter().chain(pair.later.keys()).chain(&pair.aside);
        let mut waiting: BTreeSet<_> = waiting.collect();
        waiting.retain(|next| !pair.held.contains_key(next));
        for worker in self.running.values() {
            if worker.pair == name && pair.connects(&worker.settings) {
                waiting.remove(&Next::Resume(worker.request.clone()));
                found.running += 1;
                found.received += worker.received.load(Ordering::Relaxed).min(worker.total);
                found.total += worker.total;
            }
        }
        found.waiting = waiting.len() as u64;
        found.held = pair.held.len() as u64;
        (found != sync_client::Downloads::default()).then_some(found)
    }

    /// Look at put.io again. Files that still wait for the user say so again after that.
    pub(super) fn check_now(&mut self, name: &str) {
        if let Some(pair) = self.pairs.get_mut(name) {
            pair.held.clear();
            pair.checks = Backoff::default();
            pair.check = Instant::now();
        }
    }

    /// Look at put.io again, and try every file of this folder pair.
    pub(super) fn retry(&mut self, name: &str) {
        if let Some(pair) = self.pairs.get_mut(name) {
            pair.aside
                .extend(std::mem::take(&mut pair.later).into_keys());
            pair.trouble = None;
            pair.has_space();
            pair.surveys = Backoff::default();
        }
        self.check_now(name);
    }

    /// No worker runs, and every result is in the journal.
    pub(super) fn ended(&self) -> bool {
        self.running.is_empty() && self.ended.is_empty()
    }

    /// Ready once a worker ended.
    pub(super) fn poll_ended(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        match self.workers.poll_join_next_with_id(cx) {
            Poll::Ready(Some(ended)) => {
                self.ended.push_back(ended);
                Poll::Ready(())
            }
            _ => Poll::Pending,
        }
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
        let Some(schedule) = self.schedule else {
            return Ok(None);
        };
        let account = owner.account().filter(|_| !stopped(profile));
        if self.current.map(|(current, _)| current) != account {
            self.pause();
        }
        let ended = self.ended.pop_front();
        if let Some(ended) = ended.or_else(|| self.workers.try_join_next_with_id()) {
            self.settle(profile, ended)?;
            return Ok(NOW);
        }
        let Some(account) = account else {
            return Ok(None);
        };
        self.reload(profile, account)?;
        let waiting = |pair: &Pair| pair.next_check(self.quiet);
        let due = self
            .pairs
            .iter()
            .filter(|(_, pair)| waiting(pair) <= Instant::now());
        let check = due.min_by_key(|(_, pair)| pair.wanted_check());
        if let Some(name) = check.map(|(name, _)| name.clone()) {
            self.check(&name, schedule, owner, profile, runtime, inbox)?;
            return Ok(NOW);
        }
        if std::mem::take(&mut self.surveyed)
            && self.start_next(schedule, profile, account, runtime)? == NOW
        {
            return Ok(NOW);
        }
        let reading = profile.reading();
        for pair in self.pairs.values_mut() {
            if pair.reading && !reading {
                pair.reading = false;
                pair.survey = Some(Instant::now());
            }
        }
        let due = self.pairs.iter_mut();
        let due = due.filter(|(_, pair)| pair.survey.is_some_and(|at| at <= Instant::now()));
        if let Some((name, pair)) = due.min_by_key(|(_, pair)| pair.survey) {
            let outdated = survey(name, pair, profile, account);
            self.cancel(|worker| outdated.contains(&worker.request));
            self.surveyed = true;
            return Ok(NOW);
        }
        if profile.clean_stages(account, |_| Ok(()))? {
            return Ok(NOW);
        }
        let wait = self.start_next(schedule, profile, account, runtime)?;
        if wait == NOW {
            return Ok(NOW);
        }
        let reads = self.pairs.values().any(|pair| pair.reading);
        let reads = reads.then_some(Duration::from_secs(1));
        let pairs = self
            .pairs
            .values()
            .flat_map(|pair| [Some(pair.next_check(self.quiet)), pair.survey]);
        let pairs = pairs.flatten().map(remaining);
        let time = owner.trusted_time();
        let cleaning = time.map_or(Ok(false), |now| profile.clean_previous(now))?;
        let cleaning = cleaning.then_some(Duration::from_secs(1));
        Ok(pairs.chain(reads).chain(wait).chain(cleaning).min())
    }

    /// Start a file if one may start now. Otherwise return how long to wait, if a limit says so.
    fn start_next(
        &mut self,
        schedule: Schedule,
        profile: &mut Profile,
        account: u64,
        runtime: &Runtime,
    ) -> io::Result<Option<Duration>> {
        if self.running.len() >= schedule.at_once {
            return Ok(None);
        }
        let (limits, now) = (profile.deadlines(), SystemTime::now());
        let limit = limits.api(now)?.max(limits.media(now)?);
        let limit = limit.and_then(|at| at.duration_since(now).ok());
        let offline = self.offline.until.filter(|_| self.offline.waits());
        if let Some(wait) = limit.or_else(|| offline.map(remaining)) {
            return Ok(Some(wait.max(Duration::from_millis(1))));
        }
        Ok(NOW.filter(|_| self.start(profile, account, runtime)))
    }

    /// Stop every worker and forget the queues. The journal keeps every download.
    fn pause(&mut self) {
        self.cancel(|_| true);
        self.pairs.clear();
        self.current = None;
        self.route = None;
        self.offline = Backoff::default();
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
            return Ok(());
        }
        let wanted = profile.download_pairs(account)?;
        self.pace.set(profile.current()?.1);
        let mut old = std::mem::take(&mut self.pairs);
        for (name, mut settings) in wanted {
            let limit = settings.download_limit_kib.take();
            let kept = old.remove(&name).filter(|pair| pair.connects(&settings));
            let mut pair = kept.unwrap_or_else(|| Pair::new(settings.clone()));
            if pair.settings != settings {
                pair.settings = settings;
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
        profile.drop_orphans(account)?;
        self.offline = Backoff::default();
        self.current = current;
        Ok(())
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
        let warning = self.warning(profile);
        let mut pending = owner.glance(profile)?;
        self.show(&mut pending);
        let Some(pair) = self.pairs.get_mut(name) else {
            return Ok(());
        };
        let looking = || Some(LOOKING.into());
        pending.warning = pending.warning.or(warning).or_else(looking);
        let start = Instant::now();
        let listing = owner.listing(profile, pair.settings.remote);
        match runtime.block_on(attend(inbox, None, &Ok(pending), listing)) {
            Ok(Ok((catalog, route))) => {
                pair.source = Some(Source::new(catalog, BTreeMap::new())?);
                pair.check = Instant::now() + schedule.every;
                pair.checks = Backoff::default();
                pair.survey = Some(Instant::now());
                pair.surveys = Backoff::default();
                pair.later.values_mut().for_each(Backoff::end);
                pair.recovered();
                self.route = Some(route);
                self.offline = Backoff::default();
            }
            Ok(Err(error)) => {
                pair.trouble("check put.io", &error);
                pair.checks.fail(LONGEST);
            }
            Err(_) => (),
        }
        self.quiet = Instant::now() + start.elapsed();
        Ok(())
    }

    /// Start the next file, folder pairs in turn. Return whether anything changed.
    fn start(&mut self, profile: &mut Profile, account: u64, runtime: &Runtime) -> bool {
        let after = self.pairs.range::<str, _>((
            std::ops::Bound::Excluded(self.last.as_str()),
            std::ops::Bound::Unbounded,
        ));
        let ready = |(_, pair): &(&String, &Pair)| !pair.next.is_empty();
        let Some(name) = after
            .chain(&self.pairs)
            .find(ready)
            .map(|(name, _)| name.clone())
        else {
            return false;
        };
        self.last.clone_from(&name);
        let Some(pair) = self.pairs.get_mut(&name) else {
            return false;
        };
        let (Some(next), Some(source), Some(route)) =
            (pair.next.pop_front(), &pair.source, &self.route)
        else {
            pair.next.clear();
            return false;
        };
        let missing = profile.missing_bytes(source, &next).unwrap_or(0);
        let mut key = next.clone();
        let begun = begin(profile, account, &name, &mut key, source);
        pair.requested(&next, &key);
        match begun {
            Ok(Some(fetch)) => {
                if pair.full.is_some_and(|full| missing >= full) {
                    pair.has_space();
                    pair.recovered();
                }
                let (cancel, cancelled) = watch::channel(false);
                let (route, limits) = (route.clone(), profile.deadlines());
                let paces = [self.pace.clone(), pair.pace.clone()];
                let request = fetch.operation().id.clone();
                let total = fetch.operation().version().size;
                let received = Arc::new(AtomicU64::new(total.saturating_sub(missing)));
                let counter = Arc::clone(&received);
                let handle = runtime.handle().clone();
                let worker = self.workers.spawn_blocking_on(
                    move || {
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
                        received,
                        total,
                        settings: pair.settings.clone(),
                        pair: name,
                        request,
                        cancel,
                    },
                );
            }
            Ok(None) => {
                pair.undone();
                pair.later.remove(&key);
            }
            Err(error) => {
                if limited(profile, &error) {
                    pair.next.push_back(key);
                } else if error.kind() == io::ErrorKind::StorageFull {
                    pair.no_space(profile, account, key, &error);
                } else if destination_was_missing(&error) {
                    pair.next.push_front(key);
                    pair.pause("download", &error);
                } else {
                    pair.fail(profile, account, key, &error);
                }
            }
        }
        true
    }

    /// Publish a finished file, or decide when to continue. After a pause, only record how the
    /// download ended.
    fn settle(
        &mut self,
        profile: &mut Profile,
        ended: Result<(Id, Fetched), JoinError>,
    ) -> io::Result<()> {
        let id = match &ended {
            Ok((id, _)) => *id,
            Err(error) => error.id(),
        };
        let Some(worker) = self.running.remove(&id) else {
            return Ok(());
        };
        let cancelled = *worker.cancel.borrow();
        let next = Next::Resume(worker.request.clone());
        let now = profile.now();
        let finished = match ended {
            Ok((_, fetched)) => profile.finish_fetch(fetched, now, |_| Ok(())),
            Err(error) => Err(io::Error::other(error)),
        };
        let Some((account, _)) = self.current else {
            return Ok(());
        };
        let pair = self.pairs.get_mut(&worker.pair);
        let Some(pair) = pair.filter(|pair| pair.connects(&worker.settings)) else {
            return profile.drop_orphans(account);
        };
        let result = match (&finished, &pair.source) {
            (Ok(_), Some(source)) => publish(profile, account, &worker.request, source),
            _ => finished.map(drop),
        };
        match result {
            Ok(()) => {
                self.offline = Backoff::default();
                pair.undone();
                pair.later.remove(&next);
                pair.aside.remove(&next);
                pair.recovered();
            }
            Err(_) if cancelled => {
                profile.drop_orphans(account)?;
                pair.aside.insert(next);
                pair.survey = Some(Instant::now());
            }
            Err(error) if error.kind() == io::ErrorKind::NotConnected => {
                self.offline.fail(SHORT);
                eprintln!("Downloads wait: {error}");
                pair.next.push_back(next);
            }
            Err(error) if limited(profile, &error) => pair.next.push_back(next),
            Err(error) if error.kind() == io::ErrorKind::StorageFull => {
                pair.no_space(profile, account, next, &error);
            }
            Err(error) => pair.fail(profile, account, next, &error),
        }
        Ok(())
    }
}

fn remaining(at: Instant) -> Duration {
    at.saturating_duration_since(Instant::now())
}

/// The deadline of the account already delays every download.
fn limited(profile: &Profile, error: &io::Error) -> bool {
    let (limits, now) = (profile.deadlines(), SystemTime::now());
    let active =
        |at: io::Result<Option<SystemTime>>| at.is_ok_and(|at| at.is_some_and(|at| at > now));
    error.kind() == io::ErrorKind::WouldBlock
        && (active(limits.api(now)) || active(limits.media(now)))
}

fn stopped(profile: &Profile) -> bool {
    profile.runtime().map_or(true, |(_, stopped)| stopped)
}

/// Why the first of these files does not follow its place on put.io.
fn explain(pair: &str, kept: &[Kept]) -> Option<String> {
    let first = kept.first()?;
    let (path, listed) = (first.path.display(), first.listed.display());
    let mut text = match &first.reason {
        Reason::Edited => format!(
            "{pair}: You changed {path}, so Sync leaves it there. On put.io it is now {listed}."
        ),
        Reason::NameTaken => format!(
            "{pair}: Sync cannot move {path} to {listed}, because another item has that name. Rename or move that item."
        ),
        Reason::FolderTaken => format!(
            "{pair}: Sync cannot move {path} to {listed}, because an item here has the name of that folder, perhaps with other capital letters. Rename that item here or on put.io."
        ),
        Reason::FolderCase => {
            let [here, name] = [&first.path, &first.listed]
                .map(|path| path.file_name().unwrap_or_default().to_string_lossy());
            if same_text(&here, &name) {
                format!(
                    "{pair}: The folder {path} has the same name on put.io, but its accents are stored differently. Rename the folder here to another name, and then to {name}. Until then, its files get no new versions."
                )
            } else {
                format!(
                    "{pair}: The folder {path} has the name {name} on put.io. Rename it here to {name}. Until then, its files get no new versions."
                )
            }
        }
        Reason::Linked => format!(
            "{pair}: Sync cannot move {path} to {listed}, because the file has a second name (hard link) on this drive."
        ),
        Reason::Elsewhere => format!(
            "{pair}: {path} has another place on put.io now: {listed}. Sync leaves a file that was moved here where it is."
        ),
        Reason::FolderRemoved => format!(
            "{pair}: {path} is now {listed} on put.io. You removed that folder here, so Sync leaves the file where it is."
        ),
        Reason::Unusable => format!(
            "{pair}: Sync cannot move {path} to {listed}, because this computer cannot use that name or such a long path. Change it on put.io."
        ),
        Reason::Failed(error) => {
            format!("{pair}: Sync cannot move {path} to {listed}. {error}")
        }
    };
    match kept.len() - 1 {
        0 => (),
        1 => text.push_str(" One more item stays where it is."),
        more => text.push_str(&format!(" {more} more items stay where they are.")),
    }
    Some(text)
}

#[test]
fn a_folder_with_another_form_of_its_name_says_what_to_do() {
    let text = |path: &str, listed: &str| {
        let folder = Kept {
            path: path.into(),
            listed: listed.into(),
            reason: Reason::FolderCase,
        };
        explain("films", &[folder]).expect("a text")
    };
    assert_eq!(
        text("TV/Show", "TV/SHOW"),
        "films: The folder TV/Show has the name SHOW on put.io. Rename it here to SHOW. \
         Until then, its files get no new versions."
    );
    let (here, listed) = ("TV/e\u{301}te\u{301}", "TV/\u{e9}t\u{e9}");
    assert_eq!(
        text(here, listed),
        "films: The folder TV/e\u{301}te\u{301} has the same name on put.io, but its accents are \
         stored differently. Rename the folder here to another name, and then to \u{e9}t\u{e9}. \
         Until then, its files get no new versions."
    );
}

/// Compare the folders, and return the running downloads that put.io no longer lists.
fn survey(name: &str, pair: &mut Pair, profile: &mut Profile, account: u64) -> Vec<String> {
    pair.survey = None;
    pair.reading = false;
    let Some(source) = &pair.source else {
        return Vec::new();
    };
    let read = || Ok(source.clone());
    match profile.survey(account, name, source, read, |_| Ok(())) {
        Ok(survey) => {
            pair.surveys = Backoff::default();
            pair.kept = explain(name, &survey.kept);
            pair.reading = survey.checking;
            pair.undoing = survey.undoing;
            let again = survey.again || survey.dropping || survey.removed.is_some();
            pair.next = survey.next;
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
            pair.recovered();
            let waiting = pair.later.values().chain([&pair.space]);
            let waiting = waiting.filter(|later| later.waits());
            pair.survey = waiting.filter_map(|later| later.until).min();
            if again {
                pair.survey = Some(Instant::now());
            }
            for (next, error) in stuck {
                if !pair.later.get(&next).is_some_and(Backoff::waits) {
                    pair.fail(profile, account, next, &error);
                }
            }
            survey.outdated
        }
        Err(error) => {
            pair.pause("compare the folders", &error);
            Vec::new()
        }
    }
}

/// Record the request, reserve its space and open its staged file. `None` when nothing is left to
/// fetch. `next` becomes the request.
fn begin(
    profile: &mut Profile,
    account: u64,
    pair: &str,
    next: &mut Next,
    source: &Source,
) -> io::Result<Option<sync_core::profile::Fetch>> {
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
    match profile.start_fetch(account, &request, now, read, |_| Ok(()))? {
        Started::Fetch(fetch) => Ok(Some(fetch)),
        Started::Settled(_) => publish(profile, account, &request, source).map(|()| None),
    }
}

fn publish(profile: &mut Profile, account: u64, request: &str, source: &Source) -> io::Result<()> {
    for goal in [Goal::Verify, Goal::Commit] {
        let read = || Ok(source.clone());
        let now = profile.now();
        profile.advance(account, request, goal, now, read, |_| Ok(()))?;
    }
    Ok(())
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
        received: Arc::default(),
        total: 1,
        pair: "films".into(),
        settings: films(),
        request: "request".into(),
        cancel: watch::Sender::new(true),
    };
    downloads.running.insert(handle.id(), worker);
    handle.abort();
    let ended = runtime.block_on(downloads.workers.join_next_with_id());
    downloads.settle(&mut profile, ended.expect("a worker"))?;
    let pair = &downloads.pairs["films"];
    assert!(pair.survey.is_some());
    let shown = downloads.progress("films", pair).unwrap_or_default();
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
