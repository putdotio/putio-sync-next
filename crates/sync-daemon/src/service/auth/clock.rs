//! The clock of put.io. A wrong local clock must never make a file look old.

#[cfg(test)]
mod tests;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};
use tokio::time::Instant;

const DAY: Duration = Duration::from_secs(24 * 3600);

/// When put.io sent its last reply, and when it arrived.
#[derive(Clone, Default)]
pub(super) struct ServerTime(Arc<Mutex<Option<(SystemTime, Instant)>>>);

impl ServerTime {
    pub(super) fn heard(&self, date: SystemTime, arrived: Instant) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some((date, arrived));
    }

    /// The time by the clock of put.io. `None` without a reply from the last day, or while the
    /// local clock is more than a day away. The monotonic clock can stand still while the computer
    /// sleeps, so the result can be late but never early.
    pub(super) fn trusted(&self, local: SystemTime, now: Instant) -> Option<SystemTime> {
        let (date, arrived) = (*self.0.lock().unwrap_or_else(PoisonError::into_inner))?;
        let passed = now
            .checked_duration_since(arrived)
            .filter(|passed| *passed <= DAY)?;
        let time = date.checked_add(passed)?;
        let apart = local
            .duration_since(time)
            .unwrap_or_else(|error| error.duration());
        (apart <= DAY).then_some(time)
    }
}
