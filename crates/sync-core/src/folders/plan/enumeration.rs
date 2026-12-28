//! Only the walks run off the owner thread. A slow walk retains its result for the
//! next scheduler turn. Cancelling a survey drops the receiver, never joins a drive.
use super::{Catalog, Filters, Limit, Local, Poll, Stamp, local, scan};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::Duration;

static ACTIVE: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
// A blocked syscall cannot be cancelled. Leave room for other pairs even with
// eight stuck shares, but bound the threads across reconfiguration and Stop/Start.
const WORKERS: usize = 16;

struct Slot(PathBuf);

impl Slot {
    fn take(path: &Path) -> Option<Self> {
        let mut active = ACTIVE.lock().unwrap();
        (active.len() < WORKERS && active.insert(path.to_owned())).then(|| Self(path.to_owned()))
    }
}

#[test]
fn blocked_walks_stay_bounded_until_the_syscall_returns() {
    let mut slots: Vec<_> = (0..WORKERS)
        .map(|n| Slot::take(Path::new(&format!("held-{n}"))).unwrap())
        .collect();
    assert!(Slot::take(Path::new("next")).is_none());
    slots.pop();
    assert!(Slot::take(Path::new("held-0")).is_none());
    assert!(Slot::take(Path::new("next")).is_some());
}

#[test]
fn other_progress_cannot_cover_a_stop_start_gap_or_a_same_pair_write() -> io::Result<()> {
    let mut scan = SurveyScan {
        pair: "slow".into(),
        ..SurveyScan::default()
    };
    scan.ready(1, 10)?;
    scan.other_pair_progress("healthy", 10, 15);
    assert_eq!(scan.generation, Some((1, 15)));
    scan.other_pair_progress("slow", 15, 16);
    scan.other_pair_progress("healthy", 17, 20);
    assert_eq!(scan.generation, Some((1, 15)));
    Ok(())
}

impl Drop for Slot {
    fn drop(&mut self) {
        ACTIVE.lock().unwrap().remove(&self.0);
    }
}

#[derive(Default)]
pub(super) struct Entries {
    pub local: BTreeMap<PathBuf, Local>,
    pub stamps: BTreeMap<u64, Stamp>,
    pub sizes: BTreeMap<u64, u64>,
}

pub(super) enum Complete {
    Read(Entries),
    Checked(Box<Poll>),
}

struct Walk {
    receive: mpsc::Receiver<io::Result<Entries>>,
    checking: Option<Box<Poll>>,
    _active: Arc<()>,
}

/// One scheduled comparison. Neither the profile nor a database handle goes to a worker.
#[derive(Default)]
pub struct SurveyScan {
    walk: Option<Walk>,
    ready: Option<Complete>,
    // Keep the original move queue and interrupted-update errors on the owner.
    // The second checked poll supplies evidence only for removals.
    pub(crate) confirming: Option<Box<OriginalSurvey>>,
    generation: Option<(u64, u64)>,
    listing: Weak<Catalog>,
    pair: String,
}

pub(crate) struct OriginalSurvey {
    pub scan: Poll,
    pub stuck: Vec<(String, io::Error)>,
}

impl SurveyScan {
    /// A scheduled comparison has yielded to the daemon.
    pub fn pending(&self) -> bool {
        self.generation.is_some()
    }

    /// The owner ran only this other pair between the two cursor reads. Never
    /// bridge an earlier gap: it can include a Stop followed immediately by Start.
    pub fn other_pair_progress(&mut self, other: &str, before: u64, after: u64) {
        if self.pair != other
            && let Some((_, cursor)) = &mut self.generation
            && *cursor == before
        {
            *cursor = after;
        }
    }

    /// A complete, equivalent listing can replace the old one during a walk.
    /// Always use the new listing's age and the current notification guards.
    pub fn relisted(&mut self, catalog: &Arc<Catalog>) {
        if self.pending() && self.listing.upgrade().as_ref() == Some(catalog) {
            self.listing = Arc::downgrade(catalog);
        } else {
            *self = Self::default();
        }
    }

    pub(crate) fn bind(&mut self, catalog: &Arc<Catalog>, pair: &str) {
        if self.pair != pair || self.listing.as_ptr() != Arc::as_ptr(catalog) {
            *self = Self {
                listing: Arc::downgrade(catalog),
                pair: pair.into(),
                ..Self::default()
            };
        }
    }

    /// Recheck the generation even if Stop and Start both ran between scheduler turns.
    pub(crate) fn ready(&mut self, revision: u64, cursor: u64) -> io::Result<bool> {
        let generation = Some((revision, cursor));
        if self.generation != generation {
            self.walk = None;
            self.ready = None;
            self.confirming = None;
            self.generation = generation;
        }
        self.receive(Duration::ZERO)
    }

    fn receive(&mut self, wait: Duration) -> io::Result<bool> {
        let Some(walk) = &mut self.walk else {
            return Ok(true);
        };
        let entries = match walk.receive.recv_timeout(wait) {
            Ok(result) => result?,
            Err(mpsc::RecvTimeoutError::Timeout) => return Ok(false),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("Directory reader ended."));
            }
        };
        self.ready = Some(match walk.checking.take() {
            Some(poll) => Complete::Checked(poll),
            None => Complete::Read(entries),
        });
        self.walk = None;
        Ok(true)
    }

    pub(super) fn read(
        &mut self,
        path: &Path,
        dir: File,
        filters: &Filters,
        limit: Limit,
        staging: Option<&local::Staging>,
        check: Option<(BTreeMap<PathBuf, Local>, Poll)>,
    ) -> io::Result<Option<Complete>> {
        if self.ready.is_some() {
            return Ok(self.ready.take());
        }
        let Some(slot) = Slot::take(path) else {
            return Ok(None);
        };
        let (expected, checking) = check.map(|(local, plan)| (local, Box::new(plan))).unzip();
        let (send, receive) = mpsc::sync_channel(1);
        let filters = filters.clone();
        let staging = staging.cloned();
        let active = Arc::new(());
        let running = Arc::downgrade(&active);
        std::thread::Builder::new()
            .name("survey".into())
            .spawn(move || {
                let mut entries = Entries::default();
                let found = expected
                    .is_none()
                    .then_some((&mut entries.stamps, &mut entries.sizes));
                let result = scan(&dir, None, &filters, limit, staging.as_ref(), found, || {
                    running.strong_count() == 0
                })
                .and_then(|local| {
                    if let Some(expected) = expected {
                        if expected != local {
                            return Err(super::incomplete());
                        }
                    } else {
                        entries.local = local;
                    }
                    Ok(entries)
                });
                // Closing a handle on a network filesystem can also wait.
                drop(dir);
                drop(slot);
                let _ = send.send(result);
            })?;
        // Keep short walks in one scheduler turn. Never make a slow one start over.
        self.walk = Some(Walk {
            receive,
            checking,
            _active: active,
        });
        self.receive(Duration::from_millis(20))?;
        Ok(self.ready.take())
    }
}
