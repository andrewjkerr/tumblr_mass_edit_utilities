//! The log of calls made to Tumblr (see `api_calls`).

use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

/// Write down that a call was made.
pub async fn record(pool: &PgPool, user_id: Option<Uuid>) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO api_calls (user_id) VALUES ($1)")
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// How many calls were made in the last `hours` hours, by everyone (`user_id: None`) or by
/// one user.
pub async fn count_in_window(
    pool: &PgPool,
    user_id: Option<Uuid>,
    hours: i32,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM api_calls
         WHERE at > now() - make_interval(hours => $2) AND ($1::uuid IS NULL OR user_id = $1)",
    )
    .bind(user_id)
    .bind(hours)
    .fetch_one(pool)
    .await
}

/// [`count_in_window`] over the last 24 hours.
pub async fn count_last_day(pool: &PgPool, user_id: Option<Uuid>) -> Result<i64, sqlx::Error> {
    count_in_window(pool, user_id, 24).await
}

/// The time of the call at position `offset` (0 = oldest) among the calls in the last `hours`
/// hours. Used to work out when enough old calls will have aged out of the window.
pub async fn nth_oldest_in_window(
    pool: &PgPool,
    user_id: Option<Uuid>,
    hours: i32,
    offset: i64,
) -> Result<Option<OffsetDateTime>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT at FROM api_calls
         WHERE at > now() - make_interval(hours => $2) AND ($1::uuid IS NULL OR user_id = $1)
         ORDER BY at OFFSET $3 LIMIT 1",
    )
    .bind(user_id)
    .bind(hours)
    .bind(offset)
    .fetch_optional(pool)
    .await
}
