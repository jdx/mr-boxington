//! Bounds the wall clock a session loses to a remote that keeps failing.
//!
//! A per-request deadline cannot bound what a session pays for an unhealthy
//! remote, because every object is charged that deadline again. Reads and
//! uploads are best effort, so once the losses of one kind add up past a
//! budget the session stops making that kind of request and builds locally.
//! The cache server, an S3 bucket, and an OCI registry share this.

use crate::{is_registry_throttled, is_transient, is_write_conflict};
use jdx_err::{Result, bail};
use log::warn;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

tokio::task_local! {
    /// Time the running attempt spent waiting out a throttle pause, which is
    /// not time lost to a failing remote.
    static PAUSED: std::cell::Cell<Duration>;
}

pub(crate) fn note_paused(waited: Duration) {
    let _ = PAUSED.try_with(|paused| paused.set(paused.get() + waited));
}

tokio::task_local! {
    /// The deadline of the lookup running on this task, if any.
    pub(crate) static LOOKUP_DEADLINE: LookupDeadline;
}

/// How long a lookup may wait on a throttling registry, counted from the
/// first 429 it sees.
pub(crate) struct LookupDeadline {
    limit: Duration,
    first_throttled: Mutex<Option<Instant>>,
}

impl LookupDeadline {
    pub(crate) fn new(limit: Duration) -> Self {
        Self {
            limit,
            first_throttled: Mutex::new(None),
        }
    }

    pub(crate) fn note_throttled(&self) {
        self.first_throttled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(Instant::now);
    }

    /// Not transient: retrying would give every attempt a fresh deadline, and
    /// charging it to the upload budget would blame the uploads for time the
    /// lookup lost. A repair that hits it fails once and is retried by a later
    /// build.
    pub(crate) fn check(&self) -> Result<()> {
        let first = *self
            .first_throttled
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if first.is_some_and(|first| first.elapsed() > self.limit) {
            bail!("lookup still throttled after {:?}", self.limit);
        }
        Ok(())
    }

    /// The longest this lookup can still wait before its deadline.
    pub(crate) fn remaining(&self) -> Duration {
        let first = *self
            .first_throttled
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.limit
            .saturating_sub(first.map(|first| first.elapsed()).unwrap_or_default())
    }
}

/// Wall clock a session may lose to failed requests of one kind before it
/// stops making them.
pub(crate) struct StallBudget {
    /// What is abandoned, as the warning and errors name it: "reads" or
    /// "uploads".
    what: &'static str,
    budget: Duration,
    lost_nanos: AtomicU64,
    abandoned: AtomicBool,
    /// Requests wait here after the remote answered 429, so one throttled
    /// request slows every request instead of each one retrying alone.
    pause_until: Mutex<Option<Instant>>,
    /// Consecutive throttled answers since the last success.
    throttle_streak: AtomicU32,
    /// Wall clock spent paused for throttling.
    paused_nanos: AtomicU64,
}

/// A throttled remote is healthy, only busy, so waiting for it is allowed to
/// cost this many times the stall budget before the session stops asking.
const THROTTLE_BUDGET_FACTOR: u32 = 10;
const MIN_THROTTLE_PAUSE: Duration = Duration::from_secs(1);
const MAX_THROTTLE_PAUSE: Duration = Duration::from_secs(30);

impl StallBudget {
    pub(crate) fn new(what: &'static str) -> Self {
        Self {
            what,
            // Zero keeps asking no matter how long the remote takes to fail.
            budget: Duration::ZERO,
            lost_nanos: AtomicU64::new(0),
            abandoned: AtomicBool::new(false),
            pause_until: Mutex::new(None),
            throttle_streak: AtomicU32::new(0),
            paused_nanos: AtomicU64::new(0),
        }
    }

    /// Wait out a pause a throttled answer started.
    pub(crate) async fn wait_out_pause(&self) -> Result<()> {
        loop {
            let until = *self.pause_until.lock().unwrap_or_else(|e| e.into_inner());
            let Some(wait) = until.and_then(|until| until.checked_duration_since(Instant::now()))
            else {
                return self.check();
            };
            // Sliced, so a session that gives up does not sleep out a long pause.
            let slice = wait.min(Duration::from_secs(1));
            tokio::time::sleep(slice).await;
            note_paused(slice);
            self.check()?;
        }
    }

    /// Whether no upload budget is set, so nothing bounds waits but their caps.
    pub(crate) fn is_unlimited(&self) -> bool {
        self.budget.is_zero()
    }

    /// How long throttling may hold requests up before uploads are abandoned.
    pub(crate) fn throttle_allowance(&self) -> Duration {
        self.budget.saturating_mul(THROTTLE_BUDGET_FACTOR)
    }

    /// A request that was not throttled finished: the next 429 starts the
    /// backoff over.
    pub(crate) fn succeeded(&self) {
        self.throttle_streak.store(0, Ordering::Relaxed);
    }

    /// Sleep out a pause without failing when uploads were abandoned, for
    /// reads that share the pause but outlive the uploads.
    pub(crate) async fn pause_remaining(&self) -> Result<()> {
        // The lookup deadline ends a wait, not a request: with no pause to wait
        // out this returns at once, whatever the deadline says, so a request
        // that was answered in time is not dropped before its next step.
        let check = || {
            LOOKUP_DEADLINE
                .try_with(LookupDeadline::check)
                .unwrap_or(Ok(()))
        };
        while !self.abandoned() {
            let until = *self.pause_until.lock().unwrap_or_else(|e| e.into_inner());
            let Some(wait) = until.and_then(|until| until.checked_duration_since(Instant::now()))
            else {
                return Ok(());
            };
            // A shared pause counts against a lookup as its own 429 would.
            let _ = LOOKUP_DEADLINE.try_with(LookupDeadline::note_throttled);
            check()?;
            // Sliced, so giving up on uploads or the lookup deadline ends the wait.
            let slice = wait.min(Duration::from_secs(1));
            tokio::time::sleep(slice).await;
            note_paused(slice);
            check()?;
        }
        Ok(())
    }

    /// The remote answered 429: pause every request of this kind. The pause
    /// grows with consecutive throttled answers, honours `Retry-After`, and is
    /// charged to a separate, larger budget than failed requests are.
    pub(crate) fn throttled(&self, requested: Option<Duration>) {
        let streak = self.throttle_streak.fetch_add(1, Ordering::Relaxed).min(8);
        let backoff = MIN_THROTTLE_PAUSE
            .saturating_mul(1 << streak)
            .min(MAX_THROTTLE_PAUSE);
        let jitter = 0.75 + rand::random::<f64>() * 0.5;
        let pause = requested.unwrap_or_default().max(backoff.mul_f64(jitter));
        // With no budget there is no allowance to abandon uploads at, so a
        // registry's request is the only thing that could hold waiters, and
        // it is capped instead.
        let pause = if self.budget.is_zero() {
            pause.min(MAX_THROTTLE_PAUSE)
        } else {
            pause
        };
        let target = Instant::now() + pause;
        let extension = {
            let mut until = self.pause_until.lock().unwrap_or_else(|e| e.into_inner());
            let extension = match *until {
                Some(current) if current >= target => Duration::ZERO,
                Some(current) if current > Instant::now() => target - current,
                _ => pause,
            };
            if extension > Duration::ZERO {
                *until = Some(target);
            }
            extension
        };
        if extension.is_zero() || self.budget.is_zero() {
            return;
        }
        let nanos = u64::try_from(extension.as_nanos()).unwrap_or(u64::MAX);
        let total = Duration::from_nanos(
            self.paused_nanos
                .fetch_add(nanos, Ordering::Relaxed)
                .saturating_add(nanos),
        );
        let limit = self.budget.saturating_mul(THROTTLE_BUDGET_FACTOR);
        if total >= limit && !self.abandoned.swap(true, Ordering::Relaxed) {
            // Nothing will be sent again, so nobody has to wait the pause out.
            *self.pause_until.lock().unwrap_or_else(|e| e.into_inner()) = None;
            warn!(
                "remote cache {} gave up after the remote throttled them for {total:?}, over the {limit:?} allowance; skipping them for the rest of this session",
                self.what
            );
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
    /// A wait the store asks for before the retry (`Retry-After`) is charged by
    /// [`crate::retry_async_within`], which knows whether a retry follows.
    pub(crate) async fn attempt<T>(&self, attempt: impl Future<Output = Result<T>>) -> Result<T> {
        self.wait_out_pause().await?;
        let started_at = Instant::now();
        let (result, paused) = PAUSED
            .scope(std::cell::Cell::new(Duration::ZERO), async {
                let result = attempt.await;
                (result, PAUSED.with(std::cell::Cell::get))
            })
            .await;
        if result.is_ok() {
            self.throttle_streak.store(0, Ordering::Relaxed);
        }
        if let Err(error) = &result
            && is_registry_throttled(error)
        {
            // Busy, not broken. The response that said so already started the
            // pause (once, where it was read), so only stop if uploads were
            // abandoned meanwhile.
            self.check()?;
        } else if let Err(error) = &result
            && is_transient(error)
            && !is_write_conflict(error)
        {
            // Time spent waiting out a pause is not time the remote lost us.
            self.charge(started_at.elapsed().saturating_sub(paused));
            // The charge that spends the budget ends the retries too, rather
            // than leaving `retry_async` to back off and find out next attempt.
            self.check()?;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TransientRequest;

    fn throttled(retry_after: Option<Duration>) -> jdx_err::Report {
        jdx_err::Report::new(TransientRequest::Registry {
            throttled: true,
            retry_after,
        })
    }

    #[tokio::test]
    async fn a_throttled_answer_pauses_the_next_request_without_spending_the_stall_budget() {
        let mut budget = StallBudget::new("uploads");
        budget.set_budget(Duration::from_secs(1));

        let first: Result<()> = budget
            .attempt(async {
                budget.throttled(Some(Duration::from_secs(1)));
                Err(throttled(Some(Duration::from_secs(1))))
            })
            .await;
        assert!(first.is_err());

        let started_at = Instant::now();
        budget.attempt(async { Ok(()) }).await.unwrap();
        assert!(
            started_at.elapsed() >= Duration::from_millis(900),
            "the next request must wait out the Retry-After the registry asked for"
        );
        assert!(!budget.abandoned());
    }

    #[tokio::test]
    async fn a_pause_longer_than_the_throttle_allowance_abandons_the_session() {
        let mut budget = StallBudget::new("uploads");
        budget.set_budget(Duration::from_secs(1));

        let outcome: Result<()> = budget
            .attempt(async {
                budget.throttled(Some(Duration::from_secs(3600)));
                Err(throttled(Some(Duration::from_secs(3600))))
            })
            .await;
        assert!(outcome.is_err());
        assert!(budget.abandoned());
        assert!(budget.attempt(async { Ok(()) }).await.is_err());
    }

    #[tokio::test]
    async fn throttled_answers_do_not_use_up_the_ordinary_retries() {
        let mut budget = StallBudget::new("uploads");
        budget.set_budget(Duration::from_secs(60));
        let url: url::Url = "https://registry.test/v2/".parse().unwrap();
        let calls = std::sync::atomic::AtomicU32::new(0);

        let result = crate::retry_async_within(Some(&budget), "PUT", &url, 1, || async {
            budget
                .attempt(async {
                    if calls.fetch_add(1, Ordering::Relaxed) < 3 {
                        budget.throttled(None);
                        Err(throttled(None))
                    } else {
                        Ok(())
                    }
                })
                .await
        })
        .await;

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(calls.load(Ordering::Relaxed), 4);
    }

    #[tokio::test]
    async fn a_read_gives_up_when_asked_for_a_long_wait() {
        let url: url::Url = "https://bucket.test/object".parse().unwrap();
        let calls = std::sync::atomic::AtomicU32::new(0);

        let started_at = Instant::now();
        let result: Result<()> = crate::retry_async("GET", &url, 3, || async {
            calls.fetch_add(1, Ordering::Relaxed);
            Err(throttled(Some(Duration::from_secs(3600))))
        })
        .await;

        assert!(crate::is_remote_throttled(&result.unwrap_err()));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(started_at.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn a_lookup_gives_up_at_once_when_asked_to_wait_past_its_deadline() {
        let url: url::Url = "https://registry.test/v2/".parse().unwrap();
        for throttled in [true, false] {
            let calls = std::sync::atomic::AtomicU32::new(0);
            let started_at = Instant::now();
            let result: Result<()> = LOOKUP_DEADLINE
                .scope(LookupDeadline::new(Duration::from_secs(60)), async {
                    crate::retry_async_throttled("GET", &url, 3, || async {
                        calls.fetch_add(1, Ordering::Relaxed);
                        Err(jdx_err::Report::new(TransientRequest::Registry {
                            throttled,
                            retry_after: Some(Duration::from_secs(3600)),
                        }))
                    })
                    .await
                })
                .await;

            assert!(result.is_err());
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            assert!(started_at.elapsed() < Duration::from_secs(10));
        }
    }

    #[tokio::test]
    async fn a_lookup_waits_when_its_deadline_allows_the_requested_wait() {
        let url: url::Url = "https://registry.test/v2/".parse().unwrap();
        let calls = std::sync::atomic::AtomicU32::new(0);
        let result = LOOKUP_DEADLINE
            .scope(LookupDeadline::new(Duration::from_secs(60)), async {
                crate::retry_async_throttled("GET", &url, 0, || async {
                    if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                        Err(throttled(Some(Duration::from_secs(1))))
                    } else {
                        Ok(())
                    }
                })
                .await
            })
            .await;

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn without_a_budget_a_long_retry_after_is_capped() {
        let budget = StallBudget::new("uploads");
        budget.throttled(Some(Duration::from_secs(3600)));
        let until = budget.pause_until.lock().unwrap().unwrap();
        assert!(until <= Instant::now() + MAX_THROTTLE_PAUSE + Duration::from_secs(1));
        assert!(!budget.abandoned());
    }

    #[tokio::test]
    async fn the_lookup_deadline_ends_a_wait_on_the_pause() {
        let budget = StallBudget::new("uploads");
        budget.throttled(Some(Duration::from_secs(20)));
        let deadline = LookupDeadline::new(Duration::from_millis(1500));
        deadline.note_throttled();

        let started_at = Instant::now();
        let outcome = LOOKUP_DEADLINE
            .scope(deadline, async { budget.pause_remaining().await })
            .await;

        assert!(outcome.is_err());
        assert!(started_at.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn an_expired_deadline_does_not_drop_a_request_with_no_pause_to_wait_out() {
        let budget = StallBudget::new("uploads");
        let deadline = LookupDeadline::new(Duration::ZERO);
        deadline.note_throttled();
        tokio::time::sleep(Duration::from_millis(5)).await;

        let outcome = LOOKUP_DEADLINE
            .scope(deadline, async { budget.pause_remaining().await })
            .await;

        assert!(outcome.is_ok());
    }

    #[tokio::test]
    async fn a_pause_another_request_started_counts_against_a_lookup() {
        let budget = StallBudget::new("uploads");
        budget.throttled(Some(Duration::from_secs(20)));
        let deadline = LookupDeadline::new(Duration::from_millis(1500));

        let started_at = Instant::now();
        let outcome = LOOKUP_DEADLINE
            .scope(deadline, async { budget.pause_remaining().await })
            .await;

        assert!(outcome.is_err());
        assert!(started_at.elapsed() < Duration::from_secs(10));
    }
}
