//! The posts a dry run found, saved so the user can review them (see `job_candidates`).

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// One post a dry run found that a live run would make private.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Candidate {
    pub post_id: String,
    pub post_url: String,
    /// Tumblr's date text, e.g. `2020-01-01 12:00:00 GMT`.
    pub posted: String,
    /// A short piece of the post's text (at most [`MAX_SUMMARY_CHARS`] characters).
    pub summary: String,
    pub tags: Vec<String>,
}

pub const MAX_SUMMARY_CHARS: usize = 200;

/// Save candidates. Saving the same post twice is harmless (a retried step does that).
pub async fn insert(
    conn: &mut PgConnection,
    job_id: Uuid,
    items: &[Candidate],
) -> Result<(), sqlx::Error> {
    for item in items {
        sqlx::query(
            "INSERT INTO job_candidates (job_id, post_id, post_url, posted, summary, tags)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (job_id, post_id) DO NOTHING",
        )
        .bind(job_id)
        .bind(&item.post_id)
        .bind(&item.post_url)
        .bind(&item.posted)
        .bind(
            item.summary
                .chars()
                .take(MAX_SUMMARY_CHARS)
                .collect::<String>(),
        )
        .bind(&item.tags)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// The job's candidates, in the order they were found.
pub async fn list(pool: &PgPool, job_id: Uuid) -> Result<Vec<Candidate>, sqlx::Error> {
    sqlx::query_as(
        "SELECT post_id, post_url, posted, summary, tags FROM job_candidates
         WHERE job_id = $1 ORDER BY ord",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await
}

pub async fn count(pool: &PgPool, job_id: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM job_candidates WHERE job_id = $1")
        .bind(job_id)
        .fetch_one(pool)
        .await
}
