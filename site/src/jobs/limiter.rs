//! Keeping the whole site under Tumblr's per-app rate limit (1,000 calls/hour, 5,000/day).
//!
//! Three limits apply, checked in this order:
//! 1. a Tumblr 429 pauses everything for an hour;
//! 2. the rolling 24-hour totals, kept in Postgres: one for the whole site, one per user;
//! 3. an hourly "token bucket" held in memory (this is why exactly ONE worker may run).
//!
//! The web process never blocks: it only records its calls, so they count in the totals.

use std::future::Future;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use governor::clock::{Clock, DefaultClock};
use governor::state::{InMemoryState, NotKeyed};
use governor::{Quota, RateLimiter};
use sqlx::PgPool;
use time::OffsetDateTime;

use crate::db::api_calls;
use crate::tumblr::types::UserId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub hourly: u32,
    pub daily: u32,
    pub per_user_daily: u32,
}

impl Default for Limits {
    /// Headroom below Tumblr's 1,000/hour and 5,000/day.
    fn default() -> Self {
        Limits {
            hourly: 900,
            daily: 4500,
            per_user_daily: 1500,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReason {
    Hourly,
    Daily,
    UserAllowance,
    /// Tumblr itself told us to slow down (HTTP 429).
    TumblrRateLimited,
    /// We could not read the call log, so we play safe and wait.
    Database,
}

/// "Not now; try again at `retry_at`."
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetWait {
    pub retry_at: OffsetDateTime,
    pub reason: WaitReason,
}

pub trait Budget: Send + Sync {
    /// Ask permission to make one Tumblr call on behalf of `user` (`None` before we know who).
    /// On success the call is counted.
    fn acquire(&self, user: Option<UserId>) -> impl Future<Output = Result<(), BudgetWait>> + Send;

    /// Tumblr answered 429.
    fn note_rate_limited(&self) {}
}

/// For the web process: counts calls but never says no.
#[derive(Clone)]
pub struct RecordOnlyBudget {
    pool: PgPool,
}

impl RecordOnlyBudget {
    pub fn new(pool: PgPool) -> Self {
        RecordOnlyBudget { pool }
    }
}

impl Budget for RecordOnlyBudget {
    async fn acquire(&self, user: Option<UserId>) -> Result<(), BudgetWait> {
        // Counting is best effort: a hiccup writing the log must not stop a user logging in.
        if let Err(err) = api_calls::record(&self.pool, user).await {
            tracing::error!(%err, "could not record an API call");
        }
        Ok(())
    }
}

/// For the worker: enforces all the limits.
pub struct WorkerBudget {
    pool: PgPool,
    limits: Limits,
    hourly: RateLimiter<NotKeyed, InMemoryState, DefaultClock>,
    paused_until: Mutex<Option<OffsetDateTime>>,
}

impl WorkerBudget {
    pub fn new(pool: PgPool, limits: Limits) -> Self {
        let per_hour = NonZeroU32::new(limits.hourly.max(1)).expect("max(1) is never zero");
        WorkerBudget {
            pool,
            limits,
            hourly: RateLimiter::direct(Quota::per_hour(per_hour)),
            paused_until: Mutex::new(None),
        }
    }
}

impl WorkerBudget {
    /// Is the rolling 24-hour count for `who` (everyone, or one user) below `limit`? If not,
    /// say when the oldest counted calls will have aged out enough to make room.
    async fn check_daily(
        &self,
        who: Option<UserId>,
        limit: u32,
        reason: WaitReason,
        now: OffsetDateTime,
    ) -> Result<(), BudgetWait> {
        let database_trouble = |err: sqlx::Error| {
            tracing::error!(%err, "could not read the API call log; waiting to be safe");
            BudgetWait {
                retry_at: now + time::Duration::seconds(30),
                reason: WaitReason::Database,
            }
        };

        let count = api_calls::count_last_day(&self.pool, who)
            .await
            .map_err(database_trouble)?;
        if count < i64::from(limit) {
            return Ok(());
        }
        // The counted calls, oldest first, are r0, r1, ... To get back under the limit the
        // first `count - limit + 1` of them must expire; the last of those is r[count - limit].
        let oldest = api_calls::nth_oldest_in_last_day(&self.pool, who, count - i64::from(limit))
            .await
            .map_err(database_trouble)?;
        let retry_at = oldest.map_or(now + time::Duration::hours(1), |at| {
            at + time::Duration::hours(24)
        });
        Err(BudgetWait { retry_at, reason })
    }
}

impl Budget for WorkerBudget {
    async fn acquire(&self, user: Option<UserId>) -> Result<(), BudgetWait> {
        let now = OffsetDateTime::now_utc();

        // Copy the value out so the lock is released immediately (never hold a std Mutex
        // across an `.await`).
        let paused_until = *self.paused_until.lock().expect("lock is never poisoned");
        if let Some(until) = paused_until.filter(|until| *until > now) {
            return Err(BudgetWait {
                retry_at: until,
                reason: WaitReason::TumblrRateLimited,
            });
        }

        self.check_daily(None, self.limits.daily, WaitReason::Daily, now)
            .await?;
        if let Some(user) = user {
            self.check_daily(
                Some(user),
                self.limits.per_user_daily,
                WaitReason::UserAllowance,
                now,
            )
            .await?;
        }

        // Last, because a token taken from the bucket is gone: only take one once the other
        // checks have passed.
        if let Err(not_until) = self.hourly.check() {
            let wait = not_until.wait_time_from(DefaultClock::default().now());
            return Err(BudgetWait {
                retry_at: now + wait,
                reason: WaitReason::Hourly,
            });
        }

        if let Err(err) = api_calls::record(&self.pool, user).await {
            tracing::error!(%err, "could not record an API call");
        }
        Ok(())
    }

    fn note_rate_limited(&self) {
        let until = OffsetDateTime::now_utc() + time::Duration::hours(1);
        *self.paused_until.lock().expect("lock is never poisoned") = Some(until);
        tracing::warn!(%until, "Tumblr rate limit hit: pausing all API calls for an hour");
    }
}

/// One budget type that works for both processes (the traits' futures can't be put behind
/// `dyn`, so an enum picks between them instead).
#[derive(Clone)]
pub enum BudgetKeeper {
    RecordOnly(RecordOnlyBudget),
    Worker(Arc<WorkerBudget>),
}

impl Budget for BudgetKeeper {
    async fn acquire(&self, user: Option<UserId>) -> Result<(), BudgetWait> {
        match self {
            BudgetKeeper::RecordOnly(budget) => budget.acquire(user).await,
            BudgetKeeper::Worker(budget) => budget.acquire(user).await,
        }
    }

    fn note_rate_limited(&self) {
        match self {
            BudgetKeeper::RecordOnly(budget) => budget.note_rate_limited(),
            BudgetKeeper::Worker(budget) => budget.note_rate_limited(),
        }
    }
}
