//! Speed limits that running downloads share.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::time::{Instant, sleep};

/// A changed limit applies to a waiting download after at most this long.
const NAP: Duration = Duration::from_millis(250);
/// Bytes that may pass at once, as time at full speed. It hides coarse timers.
const BURST: Duration = Duration::from_millis(100);

/// One limit in bytes per second. Clones share it.
#[derive(Clone)]
pub(super) struct Pace(Arc<Shared>);

struct Shared {
    rate: AtomicU64,
    /// Bytes sent ahead of the limit, at this time.
    ahead: Mutex<(f64, Instant)>,
}

impl Pace {
    pub(super) fn new(kib: u32) -> Self {
        Self(Arc::new(Shared {
            rate: AtomicU64::new(u64::from(kib) * 1024),
            ahead: Mutex::new((0.0, Instant::now())),
        }))
    }

    pub(super) fn set(&self, kib: u32) {
        self.0.rate.store(u64::from(kib) * 1024, Ordering::Relaxed);
    }

    /// Wait until these bytes fit the limit.
    pub(super) async fn spend(&self, bytes: usize) {
        while let Some(wait) = self.take(bytes) {
            sleep(wait.min(NAP)).await;
        }
    }

    fn take(&self, bytes: usize) -> Option<Duration> {
        let rate = self.0.rate.load(Ordering::Relaxed).max(1) as f64;
        let mut ahead = self.0.ahead.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let (bytes_ahead, since) = *ahead;
        let left = (bytes_ahead - rate * (now - since).as_secs_f64()).max(0.0);
        let over = left / rate - BURST.as_secs_f64();
        let taken = if over > 0.0 { 0.0 } else { bytes as f64 };
        *ahead = (left + taken, now);
        (over > 0.0).then(|| Duration::from_secs_f64(over))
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
}
