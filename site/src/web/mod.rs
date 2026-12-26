//! The HTTP side of the app: shared state and the router.

use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use sqlx::PgPool;

use crate::config::Config;

pub mod pages;

/// State shared by every request handler. It is cloned for each request, so anything big
/// lives behind an `Arc` (a cheap, reference-counted pointer).
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub pool: PgPool,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(pages::home))
        .route("/static/htmx.min.js", get(pages::htmx_js))
        .route("/healthz", get(healthz))
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok"
}
