//! Database setup. The query functions live in the submodules.

pub mod api_calls;
pub mod candidates;
pub mod changed_items;
pub mod connections;
pub mod jobs;
pub mod users;

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

/// Open a connection pool. A pool keeps several connections ready so concurrent requests
/// don't have to wait for each other.
pub async fn connect(database_url: &str) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(10)
        .connect(database_url)
        .await
}

/// Apply any migrations in `migrations/` that haven't run yet. `sqlx::migrate!()` embeds the
/// SQL files into the binary at compile time, so the deployed image needs no extra files.
pub async fn migrate(pool: &PgPool) -> Result<(), sqlx::migrate::MigrateError> {
    sqlx::migrate!("./migrations").run(pool).await
}
