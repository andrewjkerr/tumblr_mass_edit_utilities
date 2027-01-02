//! The HTTP side of the app: shared state and the router.

use std::sync::Arc;

use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use axum::{Router, middleware};
use sqlx::PgPool;

use crate::auth::{login, session};
use crate::config::Config;

pub mod account;
pub mod jobs_routes;
pub mod limits;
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
        .route("/privacy", get(pages::privacy))
        .route("/terms", get(pages::terms))
        .route("/dashboard", get(pages::dashboard))
        .route("/auth/login", get(login::login))
        .route("/auth/callback", get(login::callback))
        .route("/auth/logout", post(session::logout))
        .route("/blogs/{name}/privatize", get(jobs_routes::privatize_form))
        .route("/blogs/{name}/avatar", get(jobs_routes::avatar))
        .route("/jobs", post(jobs_routes::create).get(jobs_routes::list))
        .route("/jobs/{id}", get(jobs_routes::show))
        .route("/jobs/{id}/progress", get(jobs_routes::progress))
        .route(
            "/jobs/{id}/review",
            get(jobs_routes::review).post(jobs_routes::start_reviewed),
        )
        .route("/jobs/{id}/cancel", post(jobs_routes::cancel))
        .route("/jobs/{id}/pause", post(jobs_routes::pause))
        .route("/jobs/{id}/resume", post(jobs_routes::resume))
        .route("/account/delete", post(account::delete))
}

/// Wrap routes in the session middleware and attach the shared state.
pub fn build(routes: Router<AppState>, state: AppState) -> Router {
    let session_layer = session::layer(&state.pool, &state.config.session_secret);
    let login_limiter = Arc::new(limits::LoginLimiter::new(state.config.trust_forwarded_for));
    routes
        .layer(session_layer)
        // Axum's body readers (forms etc.) answer 413 for anything bigger than this.
        .layer(DefaultBodyLimit::max(limits::MAX_BODY_BYTES))
        // Added last, so it is the outermost layer: too-eager visitors are turned away before
        // a session is even created.
        .layer(middleware::from_fn_with_state(
            login_limiter,
            limits::limit_login,
        ))
        .with_state(state)
}

pub fn router(state: AppState) -> Router {
    build(routes(), state)
}

async fn healthz() -> &'static str {
    "ok"
}
