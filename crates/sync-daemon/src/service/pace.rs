//! Speed limits that running downloads share.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::time::{Instant, sleep};

/// A changed limit applies to a waiting download after at most this long.
const NAP: Duration = Duration::from_millis(250);
/// Timers are no finer than this.
const TICK: Duration = Duration::from_millis(1);
/// Bytes that may pass at once, as time at full speed. It hides coarse timers.
const BURST: Duration = Duration::from_millis(100);

/// One limit. Clones share it.
#[derive(Clone)]
pub(super) struct Pace(Arc<Mutex<State>>);

struct State {
    /// Bytes per second.
    rate: f64,
    /// How long the bytes sent so far take at this limit, beyond `since`.
    ahead: Duration,
    since: Instant,
}

fn rate(kib: u32) -> f64 {
    f64::from(kib.max(1)) * 1024.0
}

impl Pace {
    pub(super) fn new(kib: u32) -> Self {
        Self(Arc::new(Mutex::new(State {
            rate: rate(kib),
            ahead: Duration::ZERO,
            since: Instant::now(),
        })))
    }

    /// Bytes sent under a higher limit do not count again, so a lower one never stalls.
    pub(super) fn set(&self, kib: u32) {
        let mut state = self.lock();
        let old = std::mem::replace(&mut state.rate, rate(kib));
        state.ahead = state.ahead.mul_f64((old / state.rate).min(1.0));
    }

    /// Wait until these bytes fit the limit.
    pub(super) async fn spend(&self, bytes: usize) {
        while let Some(wait) = self.take(bytes) {
            sleep(wait.clamp(TICK, NAP)).await;
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        state.ahead = state.ahead.saturating_sub(now - state.since);
        state.since = now;
        state
    }

    fn take(&self, bytes: usize) -> Option<Duration> {
        let mut state = self.lock();
        if state.ahead > BURST {
            return Some(state.ahead - BURST);
        }
        let takes = Duration::from_secs_f64(bytes as f64 / state.rate);
        state.ahead += takes;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paused(test: impl Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("a runtime")
            .block_on(test);
    }

    async fn send(pace: &Pace, blocks: usize) -> Duration {
        let start = Instant::now();
        for _ in 0..blocks {
            pace.spend(8192).await;
        }
        start.elapsed()
    }

    #[test]
    fn four_downloads_share_one_limit() {
        paused(async {
            let pace = Pace::new(1024);
            let start = Instant::now();
            tokio::join!(
                send(&pace, 640),
                send(&pace, 640),
                send(&pace, 640),
                send(&pace, 640)
            );
            let took = start.elapsed().as_secs_f64();
            assert!((19.5..20.5).contains(&took), "{took}");
        });
    }

    #[test]
    fn a_changed_limit_reaches_a_waiting_download() {
        paused(async {
            let pace = Pace::new(1);
            let faster = async {
                sleep(Duration::from_secs(1)).await;
                pace.set(1024);
            };
            let (took, ()) = tokio::join!(send(&pace, 128), faster);
            assert!(took < Duration::from_secs(3), "{took:?}");
        });
    }

    #[test]
    fn quiet_time_does_not_add_up() {
        paused(async {
            let pace = Pace::new(1024);
            sleep(Duration::from_secs(60)).await;
            let took = send(&pace, 1280).await.as_secs_f64();
            assert!((9.5..10.5).contains(&took), "{took}");
        });
    }

    #[test]
    fn a_much_lower_limit_continues_at_once() {
        paused(async {
            let pace = Pace::new(1_048_576);
            send(&pace, 100_000).await;
            pace.set(100);
            let took = send(&pace, 125).await.as_secs_f64();
            assert!((9.5..10.5).contains(&took), "{took}");
        });
    }
}
