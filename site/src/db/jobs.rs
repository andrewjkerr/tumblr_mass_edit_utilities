//! The `jobs` table: what a job looks like and how to read one. Changing jobs is in
//! `crate::jobs::queue`.

use std::str::FromStr;

use serde_json::Value;
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

/// The columns of `jobs`, in the order [`JobRow`] expects. A macro (not a `const`) so it can
/// be glued into SQL strings at compile time with `concat!`.
macro_rules! job_columns {
    () => {
        "id, user_id, kind, params, status, cursor, progress, attempts, run_after, last_error, \
         cancel_requested, heartbeat_at, last_run_at, created_at, finished_at"
    };
}
pub(crate) use job_columns;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    PrivatizePosts,
    /// Makes posts an earlier job changed public again (undo).
    RestorePosts,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            JobKind::PrivatizePosts => "privatize_posts",
            JobKind::RestorePosts => "restore_posts",
        }
    }
}

impl FromStr for JobKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "privatize_posts" => Ok(JobKind::PrivatizePosts),
            "restore_posts" => Ok(JobKind::RestorePosts),
            other => Err(format!("unknown job kind {other:?}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Queued,
    Running,
    Paused,
    NeedsReauth,
    Done,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Running => "running",
            JobStatus::Paused => "paused",
            JobStatus::NeedsReauth => "needs_reauth",
            JobStatus::Done => "done",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
        }
    }

    /// Finished jobs never run again.
    pub fn is_finished(self) -> bool {
        matches!(
            self,
            JobStatus::Done | JobStatus::Failed | JobStatus::Cancelled
        )
    }
}

impl FromStr for JobStatus {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Ok(match s {
            "queued" => JobStatus::Queued,
            "running" => JobStatus::Running,
            "paused" => JobStatus::Paused,
            "needs_reauth" => JobStatus::NeedsReauth,
            "done" => JobStatus::Done,
            "failed" => JobStatus::Failed,
            "cancelled" => JobStatus::Cancelled,
            other => return Err(format!("unknown job status {other:?}")),
        })
    }
}

#[derive(Debug, Clone)]
pub struct Job {
    pub id: Uuid,
    pub user_id: Uuid,
    pub kind: JobKind,
    pub params: Value,
    pub status: JobStatus,
    pub cursor: Option<Value>,
    pub progress: Value,
    pub attempts: i32,
    pub run_after: OffsetDateTime,
    pub last_error: Option<String>,
    pub cancel_requested: bool,
    pub heartbeat_at: Option<OffsetDateTime>,
    pub last_run_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    pub finished_at: Option<OffsetDateTime>,
}

/// A row exactly as Postgres stores it (kind and status are plain text).
#[derive(sqlx::FromRow)]
pub(crate) struct JobRow {
    id: Uuid,
    user_id: Uuid,
    kind: String,
    params: Value,
    status: String,
    cursor: Option<Value>,
    progress: Value,
    attempts: i32,
    run_after: OffsetDateTime,
    last_error: Option<String>,
    cancel_requested: bool,
    heartbeat_at: Option<OffsetDateTime>,
    last_run_at: Option<OffsetDateTime>,
    created_at: OffsetDateTime,
    finished_at: Option<OffsetDateTime>,
}

impl TryFrom<JobRow> for Job {
    type Error = sqlx::Error;

    fn try_from(row: JobRow) -> Result<Job, sqlx::Error> {
        let decode = |message: String| sqlx::Error::Decode(message.into());
        Ok(Job {
            id: row.id,
            user_id: row.user_id,
            kind: row.kind.parse().map_err(decode)?,
            params: row.params,
            status: row.status.parse().map_err(decode)?,
            cursor: row.cursor,
            progress: row.progress,
            attempts: row.attempts,
            run_after: row.run_after,
            last_error: row.last_error,
            cancel_requested: row.cancel_requested,
            heartbeat_at: row.heartbeat_at,
            last_run_at: row.last_run_at,
            created_at: row.created_at,
            finished_at: row.finished_at,
        })
    }
}

/// A job by ID, but only if it belongs to `user_id`. Anyone else's job looks like it doesn't
/// exist.
pub async fn find_for_user(
    pool: &PgPool,
    user_id: Uuid,
    job_id: Uuid,
) -> Result<Option<Job>, sqlx::Error> {
    sqlx::query_as::<_, JobRow>(concat!(
        "SELECT ",
        job_columns!(),
        " FROM jobs WHERE id = $1 AND user_id = $2"
    ))
    .bind(job_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?
    .map(Job::try_from)
    .transpose()
}

/// The user's unfinished job, if they have one.
pub async fn active_for_user(pool: &PgPool, user_id: Uuid) -> Result<Option<Job>, sqlx::Error> {
    sqlx::query_as::<_, JobRow>(concat!(
        "SELECT ",
        job_columns!(),
        " FROM jobs WHERE user_id = $1 AND status IN ('queued','running','paused','needs_reauth')"
    ))
    .bind(user_id)
    .fetch_optional(pool)
    .await?
    .map(Job::try_from)
    .transpose()
}

/// The user's most recently created job, finished or not.
pub async fn latest_for_user(pool: &PgPool, user_id: Uuid) -> Result<Option<Job>, sqlx::Error> {
    sqlx::query_as::<_, JobRow>(concat!(
        "SELECT ",
        job_columns!(),
        " FROM jobs WHERE user_id = $1 ORDER BY created_at DESC LIMIT 1"
    ))
    .bind(user_id)
    .fetch_optional(pool)
    .await?
    .map(Job::try_from)
    .transpose()
}

/// The user's jobs, newest first.
pub async fn recent_for_user(
    pool: &PgPool,
    user_id: Uuid,
    limit: i64,
) -> Result<Vec<Job>, sqlx::Error> {
    sqlx::query_as::<_, JobRow>(concat!(
        "SELECT ",
        job_columns!(),
        " FROM jobs WHERE user_id = $1 ORDER BY created_at DESC LIMIT $2"
    ))
    .bind(user_id)
    .bind(limit)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(Job::try_from)
    .collect()
}
