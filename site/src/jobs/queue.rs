//! Changing jobs: adding them, claiming them for a worker, and recording how a step went.
//! Every function is one SQL statement, so each change is atomic.

use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::db::jobs::{self, Job, JobKind, JobRow, JobStatus, job_columns};

#[derive(Debug)]
pub enum EnqueueResult {
    Created(Job),
    /// The user already has an unfinished job; this is it.
    AlreadyActive(Job),
}

/// Add a job for `user_id`, unless they already have an unfinished one. The "only one"
/// rule is enforced by a unique index in the database, so it holds even when two requests
/// arrive at the same moment: one insert wins and the other is told about the winner.
pub async fn enqueue(
    pool: &PgPool,
    user_id: Uuid,
    kind: JobKind,
    params: Value,
) -> Result<EnqueueResult, sqlx::Error> {
    enqueue_with_progress(pool, user_id, kind, params, serde_json::json!({})).await
}

/// Like [`enqueue`], but the job starts with some progress already in place. A worker can
/// only ever see the job with it, because it is part of the same insert.
pub async fn enqueue_with_progress(
    pool: &PgPool,
    user_id: Uuid,
    kind: JobKind,
    params: Value,
    progress: Value,
) -> Result<EnqueueResult, sqlx::Error> {
    let inserted = sqlx::query_as::<_, JobRow>(concat!(
        "INSERT INTO jobs (user_id, kind, params, progress) VALUES ($1, $2, $3, $4) RETURNING ",
        job_columns!()
    ))
    .bind(user_id)
    .bind(kind.as_str())
    .bind(&params)
    .bind(&progress)
    .fetch_one(pool)
    .await;

    match inserted {
        Ok(row) => Ok(EnqueueResult::Created(row.try_into()?)),
        Err(sqlx::Error::Database(err)) if err.is_unique_violation() => {
            let existing = jobs::active_for_user(pool, user_id).await?;
            existing
                .map(EnqueueResult::AlreadyActive)
                .ok_or(sqlx::Error::RowNotFound)
        }
        Err(other) => Err(other),
    }
}

/// Take the next job that is due and mark it running. Among due jobs, the one that has waited
/// longest since it last ran goes first. Safe to call from many workers at once: each job goes
/// to exactly one of them.
pub async fn claim_next(pool: &PgPool) -> Result<Option<Job>, sqlx::Error> {
    // `FOR UPDATE SKIP LOCKED` locks the chosen row and makes other workers skip rows that
    // are already locked, instead of waiting for them or picking the same one.
    sqlx::query_as::<_, JobRow>(concat!(
        "UPDATE jobs SET status = 'running', heartbeat_at = now(), last_run_at = now()
         WHERE id = (
             SELECT id FROM jobs
             WHERE status = 'queued' AND run_after <= now()
             ORDER BY last_run_at NULLS FIRST, created_at
             LIMIT 1
             FOR UPDATE SKIP LOCKED
         )
         RETURNING ",
        job_columns!()
    ))
    .fetch_optional(pool)
    .await?
    .map(Job::try_from)
    .transpose()
}

/// "I'm still working on it."
pub async fn heartbeat(pool: &PgPool, job_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE jobs SET heartbeat_at = now() WHERE id = $1 AND status = 'running'")
        .bind(job_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Jobs marked running whose heartbeat is older than `older_than` belong to a worker that
/// died: put them back in the queue. Returns how many.
pub async fn requeue_stale(
    pool: &PgPool,
    older_than: std::time::Duration,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE jobs SET status = 'queued', run_after = now()
         WHERE status = 'running' AND heartbeat_at < now() - make_interval(secs => $1)",
    )
    .bind(older_than.as_secs_f64())
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Store the job's cursor and progress. Takes a plain connection so it can be part of the
/// caller's transaction.
pub async fn save_step(
    conn: &mut PgConnection,
    job_id: Uuid,
    cursor: &Value,
    progress: &Value,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE jobs SET cursor = $2, progress = $3 WHERE id = $1")
        .bind(job_id)
        .bind(cursor)
        .bind(progress)
        .execute(conn)
        .await?;
    Ok(())
}

/// Store only the job's progress (not its cursor), e.g. to remember which posts of a page
/// are still to be changed. Takes a plain connection so it can join a transaction.
pub async fn save_progress(
    conn: &mut PgConnection,
    job_id: Uuid,
    progress: &Value,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE jobs SET progress = $2 WHERE id = $1")
        .bind(job_id)
        .bind(progress)
        .execute(conn)
        .await?;
    Ok(())
}

// The functions below record how a step ended. Each one only applies to a job that is still
// `running`, so a job that was cancelled meanwhile cannot be brought back to life.

/// A step went well and there is more to do: back in the queue, immediately.
pub async fn continue_job(pool: &PgPool, job_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE jobs SET status = 'queued', run_after = now(), attempts = 0, last_error = NULL
         WHERE id = $1 AND status = 'running'",
    )
    .bind(job_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Back in the queue, but not before `when` (e.g. waiting for API budget).
pub async fn wait_until(
    pool: &PgPool,
    job_id: Uuid,
    when: OffsetDateTime,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE jobs SET status = 'queued', run_after = $2 WHERE id = $1 AND status = 'running'",
    )
    .bind(job_id)
    .bind(when)
    .execute(pool)
    .await?;
    Ok(())
}

/// A step failed in a way worth retrying: back in the queue at `when`, with the attempt count
/// and error recorded.
pub async fn schedule_retry(
    pool: &PgPool,
    job_id: Uuid,
    attempts: i32,
    when: OffsetDateTime,
    error: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE jobs SET status = 'queued', attempts = $2, run_after = $3, last_error = $4
         WHERE id = $1 AND status = 'running'",
    )
    .bind(job_id)
    .bind(attempts)
    .bind(when)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

/// The user must log in to Tumblr again before this job can continue.
pub async fn mark_needs_reauth(pool: &PgPool, job_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE jobs SET status = 'needs_reauth' WHERE id = $1 AND status = 'running'")
        .bind(job_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// End the job for good as done / failed / cancelled.
pub async fn finish(
    pool: &PgPool,
    job_id: Uuid,
    status: JobStatus,
    error: Option<&str>,
) -> Result<(), sqlx::Error> {
    debug_assert!(status.is_finished());
    sqlx::query(
        "UPDATE jobs SET status = $2, last_error = COALESCE($3, last_error), finished_at = now()
         WHERE id = $1 AND status NOT IN ('done', 'failed', 'cancelled')",
    )
    .bind(job_id)
    .bind(status.as_str())
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

/// Cancel the user's job. A job that is not mid-step is cancelled at once; a running one is
/// flagged and stops after its current step. `false` if there was nothing to cancel.
pub async fn cancel(pool: &PgPool, user_id: Uuid, job_id: Uuid) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE jobs SET
             cancel_requested = true,
             status = CASE WHEN status = 'running' THEN status ELSE 'cancelled' END,
             finished_at = CASE WHEN status = 'running' THEN finished_at ELSE now() END
         WHERE id = $1 AND user_id = $2 AND status IN ('queued', 'running', 'paused', 'needs_reauth')",
    )
    .bind(job_id)
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn is_cancel_requested(pool: &PgPool, job_id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT cancel_requested FROM jobs WHERE id = $1")
        .bind(job_id)
        .fetch_one(pool)
        .await
}

/// Pause the user's job (a queued or running one). A step already under way finishes, but
/// because every "step ended" update only applies to a `running` job, the job is not put back
/// in the queue afterwards. `false` if there was nothing to pause.
pub async fn pause(pool: &PgPool, user_id: Uuid, job_id: Uuid) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE jobs SET status = 'paused'
         WHERE id = $1 AND user_id = $2 AND status IN ('queued', 'running')",
    )
    .bind(job_id)
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Put a paused job back in the queue. `false` if it was not paused.
pub async fn resume(pool: &PgPool, user_id: Uuid, job_id: Uuid) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE jobs SET status = 'queued', run_after = now()
         WHERE id = $1 AND user_id = $2 AND status = 'paused'",
    )
    .bind(job_id)
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// The user logged in to Tumblr again: their jobs that were waiting for that can go on, with
/// a fresh set of retry attempts. Returns how many.
pub async fn requeue_needs_reauth(pool: &PgPool, user_id: Uuid) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE jobs SET status = 'queued', run_after = now(), attempts = 0, last_error = NULL
         WHERE user_id = $1 AND status = 'needs_reauth'",
    )
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}
