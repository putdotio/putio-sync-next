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

impl Point {
    pub(crate) fn record(self, count: u64) {
        if let Some(record) = RECORD.get() {
            record(self, count);
        }
    }
}
