//! Optional observations for the lab daemon. The callback must not wait or perform I/O.

use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Point {
    Collecting,
    Batch,
    BroadBatch,
    WaitMs,
    Targeted,
    /// One scan. The value is a set of `FullReason` bits, never an item identifier.
    Full,
    List,
    Continue,
    Download,
    Deferred,
    Installed,
    CommitReturned,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullReason {
    NoSource,
    Due,
    Retry,
    Connected,
    Reconnected,
    Broad,
    Overflow,
    PairRoot,
    UnsafeItem,
    UnplacedId,
    UnplacedParent,
    FolderMove,
    MissingCompanion,
    UnsafeReplacement,
    OutsidePair,
    MissingFolder,
}

impl FullReason {
    pub fn bit(self) -> u64 {
        1 << self as u8
    }

    pub fn decode(bits: u64) -> impl Iterator<Item = Self> {
        use FullReason::*;
        [
            NoSource,
            Due,
            Retry,
            Connected,
            Reconnected,
            Broad,
            Overflow,
            PairRoot,
            UnsafeItem,
            UnplacedId,
            UnplacedParent,
            FolderMove,
            MissingCompanion,
            UnsafeReplacement,
            OutsidePair,
            MissingFolder,
        ]
        .into_iter()
        .filter(move |reason| bits & reason.bit() != 0)
    }
}

static RECORD: OnceLock<fn(Point, u64)> = OnceLock::new();

pub fn observe(record: fn(Point, u64)) {
    let _ = RECORD.set(record);
}

#[cfg(test)]
thread_local! {
    static CAPTURE: std::cell::RefCell<Option<Vec<(Point, u64)>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn capture<T>(run: impl FnOnce() -> T) -> (T, Vec<Point>) {
    let (result, events) = capture_values(run);
    (result, events.into_iter().map(|(point, _)| point).collect())
}

#[cfg(test)]
pub(crate) fn capture_values<T>(run: impl FnOnce() -> T) -> (T, Vec<(Point, u64)>) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CAPTURE.take();
        }
    }
    let _reset = Reset;
    CAPTURE.set(Some(Vec::new()));
    (run(), CAPTURE.take().unwrap())
}

impl Point {
    pub(crate) fn observing() -> bool {
        #[cfg(test)]
        if CAPTURE.with_borrow(Option::is_some) {
            return true;
        }
        RECORD.get().is_some()
    }

    pub(crate) fn record(self, count: u64) {
        #[cfg(test)]
        CAPTURE.with_borrow_mut(|events| {
            if let Some(events) = events {
                events.push((self, count));
            }
        });
        if let Some(record) = RECORD.get() {
            record(self, count);
        }
    }
}
