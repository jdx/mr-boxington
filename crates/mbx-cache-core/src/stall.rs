//! Bounds the wall clock a session loses to a remote that keeps failing.
//!
//! A per-request deadline cannot bound what a session pays for an unhealthy
//! remote, because every object is charged that deadline again. Reads and
//! uploads are best effort, so once the losses of one kind add up past a
//! budget the session stops making that kind of request and builds locally.
//! Both remote backends, the cache server and an S3 bucket, share this.

use crate::{is_transient, is_write_conflict, requested_retry_wait};
use eyre::{Result, bail};
use log::warn;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Wall clock a session may lose to failed requests of one kind before it
/// stops making them.
pub(crate) struct StallBudget {
    /// What is abandoned, as the warning and errors name it: "reads" or
    /// "uploads".
    what: &'static str,
    budget: Duration,
    lost_nanos: AtomicU64,
    abandoned: AtomicBool,
}

impl StallBudget {
    pub(crate) fn new(what: &'static str) -> Self {
        Self {
            what,
            // Zero keeps asking no matter how long the remote takes to fail.
            budget: Duration::ZERO,
            lost_nanos: AtomicU64::new(0),
            abandoned: AtomicBool::new(false),
        }
    }

    pub(crate) fn set_budget(&mut self, budget: Duration) {
        self.budget = budget;
    }

    pub(crate) fn abandoned(&self) -> bool {
        self.abandoned.load(Ordering::Relaxed)
    }

    /// Fail at once if this kind of request was abandoned for the session.
    pub(crate) fn check(&self) -> Result<()> {
        if self.abandoned() {
            bail!("remote cache {} were abandoned for this session", self.what);
        }
        Ok(())
    }

    /// Charge a failure's elapsed time. Crossing the budget abandons the kind
    /// of request for the rest of the session and says so once.
    pub(crate) fn charge(&self, elapsed: Duration) {
        if self.budget.is_zero() {
            return;
        }
        let nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        let total = self
            .lost_nanos
            .fetch_add(nanos, Ordering::Relaxed)
            .saturating_add(nanos);
        if Duration::from_nanos(total) < self.budget {
            return;
        }
        if !self.abandoned.swap(true, Ordering::Relaxed) {
            warn!(
                "remote cache {} gave up after losing {:?} to failed requests, over the {:?} budget; skipping them for the rest of this session",
                self.what,
                Duration::from_nanos(total),
                self.budget
            );
        }
    }

    /// Run one attempt of a request against this budget.
    ///
    /// Only transient failures (timeouts, refused connections, 5xx) are
    /// charged: a 4xx says the request was wrong, not that the remote is
    /// unhealthy. A conflicting conditional write is retried but not charged
    /// either: it is another writer winning a race on a shared bucket.
    ///
    /// Charging each attempt, instead of each finished operation, lets every
    /// in-flight request stop at its next retry once the budget is spent, so a
    /// down remote costs about one timeout rather than one per object.
    ///
    /// A failure that asks for a wait before the retry (`Retry-After`) is
    /// charged that wait as well, since the retry loop will sleep it out. A
    /// store that asks for longer than the budget has left thereby spends it
    /// at once, instead of holding the build open for the wait.
    pub(crate) async fn attempt<T>(&self, attempt: impl Future<Output = Result<T>>) -> Result<T> {
        self.check()?;
        let started_at = Instant::now();
        let result = attempt.await;
        if let Err(error) = &result
            && is_transient(error)
            && !is_write_conflict(error)
        {
            let wait = requested_retry_wait(error).unwrap_or_default();
            self.charge(started_at.elapsed().saturating_add(wait));
            // The charge that spends the budget ends the retries too, rather
            // than leaving `retry_async` to back off and find out next attempt.
            self.check()?;
        }
        result
    }
}
