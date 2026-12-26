//! Deleting old data so we keep only what we need.

use std::time::Duration;

use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use tower_sessions::session_store::ExpiredDeletion;
use tower_sessions_sqlx_store::PostgresStore;

/// What one cleanup pass removed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CleanupReport {
    pub jobs_deleted: u64,
    pub connections_deleted: u64,
}

/// Delete finished jobs (their logs of changed posts go with them) and logins that have
/// needed reconnecting for longer than `retention`, plus expired sessions.
pub async fn run_once(pool: &PgPool, retention: Duration) -> Result<CleanupReport, sqlx::Error> {
    let seconds = retention.as_secs_f64();

    // `job_changed_items` rows are removed by the database along with their job
    // (`ON DELETE CASCADE`). Unfinished jobs have no `finished_at`, so they never match.
    let jobs = sqlx::query(
        "DELETE FROM jobs
         WHERE status IN ('done', 'failed', 'cancelled')
           AND finished_at < now() - make_interval(secs => $1)",
    )
    .bind(seconds)
    .execute(pool)
    .await?;

    // `updated_at` is set when the connection was marked as needing a re-login.
    let connections = sqlx::query(
        "DELETE FROM tumblr_connections
         WHERE needs_reauth AND updated_at < now() - make_interval(secs => $1)",
    )
    .bind(seconds)
    .execute(pool)
    .await?;

    PostgresStore::new(pool.clone())
        .delete_expired()
        .await
        .map_err(|err| {
            sqlx::Error::Protocol(format!("could not delete expired sessions: {err}"))
        })?;

    Ok(CleanupReport {
        jobs_deleted: jobs.rows_affected(),
        connections_deleted: connections.rows_affected(),
    })
}

/// Run [`run_once`] now and then an hour after each run, until `shutdown`.
pub async fn run_hourly(pool: PgPool, retention: Duration, shutdown: CancellationToken) {
    let every = Duration::from_secs(60 * 60);
    loop {
        match run_once(&pool, retention).await {
            Ok(report) if report == CleanupReport::default() => {}
            Ok(report) => tracing::info!(?report, "cleanup removed old data"),
            Err(err) => tracing::error!(%err, "cleanup failed"),
        }
        tokio::select! {
            _ = tokio::time::sleep(every) => {}
            _ = shutdown.cancelled() => return,
        }
    }
}
