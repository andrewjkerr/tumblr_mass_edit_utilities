//! The log of posts a job changed (see `job_changed_items`).

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// One post a job changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedItem {
    pub post_id: String,
    pub previous_state: String,
}

/// Record changed posts. Takes a plain connection so the caller can do it inside the same
/// transaction as saving the job's progress. Recording the same post twice is harmless.
pub async fn record(
    conn: &mut PgConnection,
    job_id: Uuid,
    blog: &str,
    items: &[ChangedItem],
) -> Result<(), sqlx::Error> {
    if items.is_empty() {
        return Ok(());
    }
    let post_ids: Vec<&str> = items.iter().map(|i| i.post_id.as_str()).collect();
    let states: Vec<&str> = items.iter().map(|i| i.previous_state.as_str()).collect();
    // UNNEST turns two arrays into rows, so one statement inserts every item.
    sqlx::query(
        "INSERT INTO job_changed_items (job_id, blog, post_id, previous_state)
         SELECT $1, $2, post_id, previous_state FROM UNNEST($3::text[], $4::text[]) AS t(post_id, previous_state)
         ON CONFLICT (job_id, post_id) DO NOTHING",
    )
    .bind(job_id)
    .bind(blog)
    .bind(&post_ids)
    .bind(&states)
    .execute(conn)
    .await?;
    Ok(())
}

/// The posts a job changed that have not been made public again yet, oldest change first.
pub async fn unrestored(pool: &PgPool, job_id: Uuid) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT post_id FROM job_changed_items
         WHERE job_id = $1 AND restored_at IS NULL ORDER BY changed_at, post_id",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await
}

/// The posts an undo job made public again, in the order they were changed.
pub async fn restored_by(pool: &PgPool, undo_job: Uuid) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT post_id FROM job_changed_items WHERE restored_by = $1 ORDER BY restored_at, post_id",
    )
    .bind(undo_job)
    .fetch_all(pool)
    .await
}

/// Note that the undo job `undo_job` made this post (changed by `job_id`) public again.
pub async fn mark_restored(
    conn: &mut PgConnection,
    job_id: Uuid,
    post_id: &str,
    undo_job: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE job_changed_items SET restored_at = now(), restored_by = $3
         WHERE job_id = $1 AND post_id = $2",
    )
    .bind(job_id)
    .bind(post_id)
    .bind(undo_job)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn count(pool: &PgPool, job_id: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM job_changed_items WHERE job_id = $1")
        .bind(job_id)
        .fetch_one(pool)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::users;
    use crate::jobs::queue::{self, EnqueueResult};

    async fn make_job(pool: &PgPool) -> Uuid {
        let user = users::upsert_with_blogs(pool, "alice", &[])
            .await
            .unwrap()
            .id;
        match queue::enqueue(
            pool,
            user,
            crate::db::jobs::JobKind::PrivatizePosts,
            serde_json::json!({}),
        )
        .await
        .unwrap()
        {
            EnqueueResult::Created(job) => job.id,
            EnqueueResult::AlreadyActive(_) => unreachable!(),
        }
    }

    fn item(id: &str) -> ChangedItem {
        ChangedItem {
            post_id: id.into(),
            previous_state: "published".into(),
        }
    }

    #[sqlx::test]
    async fn record_stores_items_and_count_sees_them(pool: PgPool) {
        let job = make_job(&pool).await;
        let mut conn = pool.acquire().await.unwrap();

        record(&mut conn, job, "alice", &[item("1"), item("2")])
            .await
            .unwrap();

        assert_eq!(count(&pool, job).await.unwrap(), 2);
    }

    #[sqlx::test]
    async fn recording_the_same_post_twice_is_harmless(pool: PgPool) {
        let job = make_job(&pool).await;
        let mut conn = pool.acquire().await.unwrap();

        record(&mut conn, job, "alice", &[item("1")]).await.unwrap();
        record(&mut conn, job, "alice", &[item("1"), item("2")])
            .await
            .unwrap();

        assert_eq!(count(&pool, job).await.unwrap(), 2);
    }
}
