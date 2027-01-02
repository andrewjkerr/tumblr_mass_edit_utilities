//! The worker loop: claim a job, run one step of it, record the result, repeat.

use std::future::Future;
use std::time::Duration;

use sqlx::PgPool;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use crate::db::jobs::{Job, JobStatus};
use crate::jobs::queue;
use crate::tumblr::error::TumblrError;

/// How a step ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    /// Went fine, more to do.
    Continue,
    /// All finished.
    Done,
    /// Can't do more until this time (e.g. the API budget is used up).
    WaitUntil(OffsetDateTime),
    /// The user has to reconnect Tumblr.
    NeedsReauth,
    /// Something went wrong that might work next time. The text is kept as the job's error.
    Retry(String),
}

impl From<&TumblrError> for StepOutcome {
    /// What a job should do next, given how a Tumblr call failed.
    fn from(error: &TumblrError) -> StepOutcome {
        match error {
            // Tumblr no longer accepts this user's tokens: they have to log in again.
            TumblrError::Unauthorized => StepOutcome::NeedsReauth,
            // Tumblr said slow down; its limits are per hour, so come back later.
            TumblrError::RateLimited => {
                StepOutcome::WaitUntil(OffsetDateTime::now_utc() + time::Duration::hours(1))
            }
            // Our own budget is used up: come back when it has room again.
            TumblrError::BudgetExhausted { retry_at, .. } => StepOutcome::WaitUntil(*retry_at),
            // Anything else might be temporary: try again with a delay.
            other => StepOutcome::Retry(describe(other)),
        }
    }
}

/// A Tumblr problem in words for the person watching the job. (The technical detail is in
/// the logs, not here.)
fn describe(error: &TumblrError) -> String {
    match error {
        TumblrError::Network(_) => "Couldn't reach Tumblr.".to_string(),
        TumblrError::Api { status, .. } if *status >= 500 => {
            format!("Tumblr had a problem on its side (error {status}).")
        }
        TumblrError::Api { status, .. } => format!("Tumblr refused a request (error {status})."),
        TumblrError::Decode(_) => "Tumblr sent a reply we couldn't read.".to_string(),
        TumblrError::Storage(_) => "Couldn't read your saved Tumblr login.".to_string(),
        // The cases below are handled before this is called; the wording is a fallback.
        TumblrError::Unauthorized => "Your Tumblr login expired.".to_string(),
        TumblrError::RateLimited => "Tumblr's rate limit was reached.".to_string(),
        TumblrError::BudgetExhausted { .. } => {
            "Waiting for room under Tumblr's limits.".to_string()
        }
    }
}

/// Something that knows how to do one step of a kind of job.
pub trait JobKindRunner: Send + Sync {
    fn run_step(&self, job: &Job) -> impl Future<Output = anyhow::Result<StepOutcome>> + Send;
}

/// A job may be tried this many times in a row before it is marked failed. With the backoff
/// below (10 s doubling up to 15 min) that rides out about an hour and a half of Tumblr being
/// down, so a short outage does not kill a job that has days of work in it.
pub const MAX_ATTEMPTS: i32 = 12;

/// How long to wait before retry number `attempts` (1, 2, 3...): 10s, 20s, 40s... capped at
/// 15 minutes, plus up to 20% extra. `jitter` is a number in `0.0..1.0` (random in production)
/// that spreads retries out so many failing jobs don't all retry at the same instant.
pub fn backoff(attempts: i32, jitter: f64) -> Duration {
    let doublings = (attempts - 1).clamp(0, 20) as u32;
    let base_ms = (10_000u64 << doublings).min(15 * 60 * 1000);
    let extra_ms = (base_ms as f64 * 0.2 * jitter) as u64;
    Duration::from_millis(base_ms + extra_ms)
}

#[derive(Debug, Clone)]
pub struct RunnerConfig {
    /// How long to sleep when there is nothing to do.
    pub poll_interval: Duration,
    /// How often to tell the database "still working" during a step.
    pub heartbeat_every: Duration,
    /// A running job with no heartbeat for this long is considered abandoned.
    pub stale_after: Duration,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        RunnerConfig {
            poll_interval: Duration::from_secs(2),
            heartbeat_every: Duration::from_secs(15),
            stale_after: Duration::from_secs(90),
        }
    }
}

/// Claim one job and run one step of it. `false` if there was no job due.
pub async fn step_once<R: JobKindRunner>(
    pool: &PgPool,
    runner: &R,
    config: &RunnerConfig,
) -> Result<bool, sqlx::Error> {
    let Some(job) = queue::claim_next(pool).await? else {
        return Ok(false);
    };
    if job.cancel_requested {
        queue::finish(pool, job.id, JobStatus::Cancelled, None).await?;
        return Ok(true);
    }

    let outcome = run_with_heartbeat(pool, runner, &job, config.heartbeat_every).await;
    record_outcome(pool, &job, outcome).await?;
    Ok(true)
}

/// Run the step, and while it runs, tell the database every so often that we are alive.
/// `select!` waits for whichever of the two happens first: the step finishing, or the timer.
async fn run_with_heartbeat<R: JobKindRunner>(
    pool: &PgPool,
    runner: &R,
    job: &Job,
    every: Duration,
) -> anyhow::Result<StepOutcome> {
    let step = runner.run_step(job);
    tokio::pin!(step);
    let mut ticker = tokio::time::interval(every);
    ticker.tick().await; // the first tick is immediate; skip it
    loop {
        tokio::select! {
            outcome = &mut step => return outcome,
            _ = ticker.tick() => {
                if let Err(err) = queue::heartbeat(pool, job.id).await {
                    tracing::warn!(%err, job = %job.id, "could not record heartbeat");
                }
            }
        }
    }
}

/// Write down how the step went.
async fn record_outcome(
    pool: &PgPool,
    job: &Job,
    outcome: anyhow::Result<StepOutcome>,
) -> Result<(), sqlx::Error> {
    // A step that blew up is just a step that should be retried.
    let outcome = outcome.unwrap_or_else(|err| {
        tracing::warn!(%err, job = %job.id, "a job step failed");
        StepOutcome::Retry("Something went wrong on our side.".to_string())
    });

    // If the user cancelled while the step was running, stop here rather than carry on.
    if outcome != StepOutcome::Done && queue::is_cancel_requested(pool, job.id).await? {
        return queue::finish(pool, job.id, JobStatus::Cancelled, None).await;
    }

    match outcome {
        StepOutcome::Continue => queue::continue_job(pool, job.id).await,
        StepOutcome::Done => queue::finish(pool, job.id, JobStatus::Done, None).await,
        StepOutcome::WaitUntil(when) => queue::wait_until(pool, job.id, when).await,
        StepOutcome::NeedsReauth => queue::mark_needs_reauth(pool, job.id).await,
        StepOutcome::Retry(message) => {
            let attempts = job.attempts + 1;
            if attempts >= MAX_ATTEMPTS {
                tracing::error!(job = %job.id, %message, "job failed after {attempts} attempts");
                queue::finish(pool, job.id, JobStatus::Failed, Some(&message)).await
            } else {
                let delay = backoff(attempts, rand::random::<f64>());
                let when = OffsetDateTime::now_utc() + delay;
                queue::schedule_retry(pool, job.id, attempts, when, &message).await
            }
        }
    }
}

/// Keep taking steps until `shutdown` is triggered. A step already under way is allowed to
/// finish first.
pub async fn run_forever<R: JobKindRunner>(
    pool: PgPool,
    runner: R,
    config: RunnerConfig,
    shutdown: CancellationToken,
) {
    let stale_check_every = Duration::from_secs(60);
    let mut last_stale_check: Option<tokio::time::Instant> = None;

    while !shutdown.is_cancelled() {
        // Now and then, rescue jobs whose worker died.
        if last_stale_check.is_none_or(|at| at.elapsed() >= stale_check_every) {
            last_stale_check = Some(tokio::time::Instant::now());
            match queue::requeue_stale(&pool, config.stale_after).await {
                Ok(0) => {}
                Ok(n) => tracing::warn!(count = n, "requeued jobs abandoned by a dead worker"),
                Err(err) => tracing::error!(%err, "could not requeue stale jobs"),
            }
        }

        match step_once(&pool, &runner, &config).await {
            Ok(true) => {} // did some work: look for more straight away
            Ok(false) => idle(&config, &shutdown).await,
            Err(err) => {
                tracing::error!(%err, "worker step failed");
                idle(&config, &shutdown).await;
            }
        }
    }
    tracing::info!("worker stopped");
}

/// Sleep for the poll interval, but wake up early if asked to shut down.
async fn idle(config: &RunnerConfig, shutdown: &CancellationToken) {
    tokio::select! {
        _ = tokio::time::sleep(config.poll_interval) => {}
        _ = shutdown.cancelled() => {}
    }
}
