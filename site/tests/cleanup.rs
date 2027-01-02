mod common;

use std::time::Duration;

use common::*;
use serde_json::json;
use sqlx::PgPool;
use tumblr_site::db::changed_items::{self, ChangedItem};
use tumblr_site::db::jobs::JobKind;
use tumblr_site::db::{connections, users};
use tumblr_site::jobs::cleanup::{CleanupReport, run_once};
use tumblr_site::jobs::queue::{self, EnqueueResult};
use tumblr_site::tumblr::types::TokenSet;
use uuid::Uuid;

const NINETY_DAYS: Duration = Duration::from_secs(90 * 24 * 60 * 60);

async fn make_user(pool: &PgPool, name: &str) -> Uuid {
    users::upsert_with_blogs(pool, name, &[]).await.unwrap().id
}

/// A job for `user` in `status`, finished `days_ago` days ago (or never), with one changed post.
async fn job(pool: &PgPool, user: Uuid, status: &str, finished_days_ago: Option<i32>) -> Uuid {
    let EnqueueResult::Created(job) =
        queue::enqueue(pool, user, JobKind::PrivatizePosts, json!({"blog": "b"}))
            .await
            .unwrap()
    else {
        panic!("user already had an active job")
    };
    sqlx::query(
        "UPDATE jobs SET status = $2,
             finished_at = CASE WHEN $3::int IS NULL THEN NULL ELSE now() - make_interval(days => $3) END
         WHERE id = $1",
    )
    .bind(job.id)
    .bind(status)
    .bind(finished_days_ago)
    .execute(pool)
    .await
    .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    changed_items::record(
        &mut conn,
        job.id,
        "b",
        &[ChangedItem {
            post_id: "1".into(),
            previous_state: "published".into(),
        }],
    )
    .await
    .unwrap();
    job.id
}

async fn exists(pool: &PgPool, sql: &'static str, id: Uuid) -> bool {
    sqlx::query_scalar::<_, i64>(sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
        > 0
}

const JOB_EXISTS: &str = "SELECT count(*) FROM jobs WHERE id = $1";
const ITEMS_EXIST: &str = "SELECT count(*) FROM job_changed_items WHERE job_id = $1";

#[sqlx::test]
async fn cleanup_deletes_old_finished_jobs_and_their_changed_items(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let done = job(&pool, user, "done", Some(91)).await;
    let failed = job(&pool, user, "failed", Some(120)).await;
    let cancelled = job(&pool, user, "cancelled", Some(400)).await;

    let report = run_once(&pool, NINETY_DAYS).await.unwrap();

    assert_eq!(report.jobs_deleted, 3);
    for id in [done, failed, cancelled] {
        assert!(!exists(&pool, JOB_EXISTS, id).await);
        assert!(
            !exists(&pool, ITEMS_EXIST, id).await,
            "the log goes with the job"
        );
    }
}

#[sqlx::test]
async fn cleanup_keeps_active_and_recent_jobs(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let bob = make_user(&pool, "bob").await;
    let recent = job(&pool, alice, "done", Some(89)).await;
    // An unfinished job is never deleted, however old it is.
    let active = job(&pool, bob, "queued", None).await;
    sqlx::query("UPDATE jobs SET created_at = now() - interval '300 days' WHERE id = $1")
        .bind(active)
        .execute(&pool)
        .await
        .unwrap();

    let report = run_once(&pool, NINETY_DAYS).await.unwrap();

    assert_eq!(report.jobs_deleted, 0);
    assert!(exists(&pool, JOB_EXISTS, recent).await);
    assert!(exists(&pool, ITEMS_EXIST, recent).await);
    assert!(exists(&pool, JOB_EXISTS, active).await);
}

#[sqlx::test]
async fn cleanup_deletes_stale_needs_reauth_connections(pool: PgPool) {
    let stale = make_user(&pool, "stale").await;
    let recent = make_user(&pool, "recent").await;
    let healthy = make_user(&pool, "healthy").await;
    let tokens = || TokenSet {
        access_token: "a".to_string().into(),
        refresh_token: Some("r".to_string().into()),
        expires_in_secs: 3600,
    };
    for user in [stale, recent, healthy] {
        connections::save(&pool, &TEST_TOKEN_KEY, user, &tokens())
            .await
            .unwrap();
    }
    connections::mark_needs_reauth(&pool, stale).await.unwrap();
    connections::mark_needs_reauth(&pool, recent).await.unwrap();
    sqlx::query(
        "UPDATE tumblr_connections SET updated_at = now() - interval '91 days' WHERE user_id = $1",
    )
    .bind(stale)
    .execute(&pool)
    .await
    .unwrap();
    // A working connection is never touched, even if it has not been updated for a long time.
    sqlx::query(
        "UPDATE tumblr_connections SET updated_at = now() - interval '200 days' WHERE user_id = $1",
    )
    .bind(healthy)
    .execute(&pool)
    .await
    .unwrap();

    let report = run_once(&pool, NINETY_DAYS).await.unwrap();

    assert_eq!(
        report,
        CleanupReport {
            jobs_deleted: 0,
            connections_deleted: 1
        }
    );
    const CONN: &str = "SELECT count(*) FROM tumblr_connections WHERE user_id = $1";
    assert!(!exists(&pool, CONN, stale).await);
    assert!(exists(&pool, CONN, recent).await);
    assert!(exists(&pool, CONN, healthy).await);
}

#[sqlx::test]
async fn cleanup_deletes_expired_sessions_only(pool: PgPool) {
    for (id, offset) in [("old", "-1 day"), ("current", "+1 day")] {
        sqlx::query("INSERT INTO tower_sessions.session (id, data, expiry_date) VALUES ($1, ''::bytea, now() + $2::interval)")
            .bind(id)
            .bind(offset)
            .execute(&pool)
            .await
            .unwrap();
    }

    run_once(&pool, NINETY_DAYS).await.unwrap();

    let remaining: Vec<String> = sqlx::query_scalar("SELECT id FROM tower_sessions.session")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(remaining, vec!["current"]);
}

#[sqlx::test]
async fn a_shorter_retention_deletes_more(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let id = job(&pool, user, "done", Some(10)).await;

    assert_eq!(run_once(&pool, NINETY_DAYS).await.unwrap().jobs_deleted, 0);
    assert!(exists(&pool, JOB_EXISTS, id).await);
    assert_eq!(
        run_once(&pool, Duration::from_secs(7 * 24 * 60 * 60))
            .await
            .unwrap()
            .jobs_deleted,
        1
    );
}
