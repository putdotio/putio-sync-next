//! Optional observations for the lab daemon. The callback must not wait or perform I/O.

use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Point {
    Collecting,
    Batch,
    BroadBatch,
    WaitMs,
    Targeted,
    Full,
    List,
    Continue,
    Download,
    Deferred,
    Installed,
    CommitReturned,
    Failed,
}

static RECORD: OnceLock<fn(Point, u64)> = OnceLock::new();

pub fn observe(record: fn(Point, u64)) {
    let _ = RECORD.set(record);
}

#[cfg(test)]
thread_local! {
    static CAPTURE: std::cell::RefCell<Option<Vec<Point>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn capture<T>(run: impl FnOnce() -> T) -> (T, Vec<Point>) {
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
    pub(crate) fn record(self, count: u64) {
        #[cfg(test)]
        CAPTURE.with_borrow_mut(|events| {
            if let Some(events) = events {
                events.push(self);
            }
        });
        if let Some(record) = RECORD.get() {
            record(self, count);
        }
    }
}
