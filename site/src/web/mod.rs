//! The HTTP side of the app: shared state and the router.

use std::sync::Arc;

use axum::Router;
use axum::routing::{get, post};
use sqlx::PgPool;

use crate::auth::{login, session};
use crate::config::Config;

pub mod account;
pub mod jobs_routes;
pub mod pages;

/// State shared by every request handler. It is cloned for each request, so anything big
/// lives behind an `Arc` (a cheap, reference-counted pointer).
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub pool: PgPool,
    /// Shared HTTP client for talking to Tumblr (it pools connections internally).
    pub http: reqwest::Client,
}

/// Every route, not yet attached to any state or middleware. Tests add their own extra routes
/// to this before calling [`build`].
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(pages::home))
        .route("/static/htmx.min.js", get(pages::htmx_js))
        .route("/healthz", get(healthz))
        .route("/dashboard", get(pages::dashboard))
        .route("/auth/login", get(login::login))
        .route("/auth/callback", get(login::callback))
        .route("/auth/logout", post(session::logout))
        .route("/blogs/{name}/privatize", get(jobs_routes::privatize_form))
        .route("/jobs", post(jobs_routes::create))
        .route("/jobs/{id}", get(jobs_routes::show))
        .route("/jobs/{id}/progress", get(jobs_routes::progress))
        .route("/jobs/{id}/cancel", post(jobs_routes::cancel))
        .route("/jobs/{id}/pause", post(jobs_routes::pause))
        .route("/jobs/{id}/resume", post(jobs_routes::resume))
        .route("/account/delete", post(account::delete))
}

/// Wrap routes in the session middleware and attach the shared state.
pub fn build(routes: Router<AppState>, state: AppState) -> Router {
    let session_layer = session::layer(&state.pool, &state.config.session_secret);
    routes.layer(session_layer).with_state(state)
}

pub fn router(state: AppState) -> Router {
    build(routes(), state)
}

async fn healthz() -> &'static str {
    "ok"
}
