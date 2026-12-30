//! Pace for work the node builds one miner at a time.
//!
//! dinerod answers 50 requests per second from one address (100 after a quiet
//! spell) and works on 64 at a time; the rest is refused. Orchard work takes
//! one request per miner, and everybody needs new work at the same moment, so
//! the pool queues these requests in order and stays below the node's limits.
//! That leaves room for its own polls, for found blocks, and for other
//! programs that ask the same node from the same address.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore, SemaphorePermit};

const AT_ONCE: usize = 16;
const AFTER_A_QUIET_SPELL: f64 = 60.0;
const PER_SECOND: f64 = 40.0;

#[derive(Debug)]
pub struct Pace {
    /// Requests that may start now, and when that was last worked out.
    allowance: Mutex<(f64, Instant)>,
    running: Semaphore,
    waiting: AtomicUsize,
}

/// Counts one miner as waiting for work until dropped, also when its wait is
/// cancelled by newer work or a lost connection.
pub struct Waiting<'a>(&'a AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            allowance: Mutex::new((AFTER_A_QUIET_SPELL, Instant::now())),
            running: Semaphore::new(AT_ONCE),
            waiting: AtomicUsize::new(0),
        }
    }
}

impl Pace {
    pub fn wait(&self) -> Waiting<'_> {
        self.waiting.fetch_add(1, Ordering::Relaxed);
        Waiting(&self.waiting)
    }

    /// Miners whose work is not built yet.
    pub fn waiting(&self) -> usize {
        self.waiting.load(Ordering::Relaxed)
    }

    /// Resolves when the next request may start, first come first served.
    /// Hold the result for as long as the request runs.
    pub async fn turn(&self) -> SemaphorePermit<'_> {
        let running = self.running.acquire().await.expect("never closed");
        // Sleeping with the lock held keeps the order; a cancelled wait
        // releases it and has taken nothing.
        let mut allowance = self.allowance.lock().await;
        loop {
            let now = Instant::now();
            let gained = now.duration_since(allowance.1).as_secs_f64() * PER_SECOND;
            *allowance = ((allowance.0 + gained).min(AFTER_A_QUIET_SPELL), now);
            if allowance.0 >= 1.0 {
                allowance.0 -= 1.0;
                return running;
            }
            let missing = (1.0 - allowance.0) / PER_SECOND;
            tokio::time::sleep(Duration::from_secs_f64(missing.max(0.001))).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn starts_a_burst_and_then_keeps_the_pace() {
        let pace = Pace::default();
        let began = Instant::now();
        for _ in 0..60 {
            drop(pace.turn().await);
        }
        assert!(began.elapsed() < Duration::from_millis(500));
        for _ in 0..20 {
            drop(pace.turn().await);
        }
        // 20 more at 40 per second.
        assert!(began.elapsed() >= Duration::from_millis(450));
    }

    #[tokio::test]
    async fn runs_only_so_many_at_once() {
        let pace = Pace::default();
        let mut running = Vec::new();
        for _ in 0..AT_ONCE {
            running.push(pace.turn().await);
        }
        let blocked = tokio::time::timeout(Duration::from_millis(100), pace.turn()).await;
        assert!(blocked.is_err());
        running.pop();
        let freed = tokio::time::timeout(Duration::from_millis(100), pace.turn()).await;
        assert!(freed.is_ok());
    }

    #[tokio::test]
    async fn a_cancelled_wait_is_no_longer_counted_and_blocks_nobody() {
        let pace = Pace::default();
        for _ in 0..60 {
            drop(pace.turn().await);
        }
        let given_up = async {
            let _waiting = pace.wait();
            assert_eq!(pace.waiting(), 1);
            loop {
                drop(pace.turn().await);
            }
        };
        let _ = tokio::time::timeout(Duration::from_millis(100), given_up).await;
        assert_eq!(pace.waiting(), 0);
        let next = tokio::time::timeout(Duration::from_millis(500), pace.turn()).await;
        assert!(next.is_ok());
    }
}
