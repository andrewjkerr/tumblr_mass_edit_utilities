//! Server-rendered pages. Each page is a struct tied to an HTML file in `templates/`;
//! askama checks the template against the struct when the program is compiled.

use askama::Template;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use tower_sessions::Session;

use crate::auth::csrf;
use crate::auth::session::{CurrentUser, logged_in_user_id};
use crate::db::{candidates, jobs, users};
use crate::web::AppState;
use crate::web::jobs_routes;

#[derive(Template)]
#[template(path = "home.html")]
pub struct HomeTemplate;

#[derive(Template)]
#[template(path = "dashboard.html")]
pub struct DashboardTemplate {
    pub tumblr_name: String,
    pub csrf: String,
    pub blogs: Vec<String>,
    pub last_job: Option<LastJob>,
    pub needs_reauth: bool,
}

/// The user's most recent job, for the card on the dashboard.
pub struct LastJob {
    pub summary: jobs_routes::JobSummary,
    /// Show a "Review posts" button (a dry run with a list of posts).
    pub can_review: bool,
}

pub async fn dashboard(
    user: CurrentUser,
    session: Session,
    State(state): State<AppState>,
) -> Response {
    let csrf = match csrf::token(&session).await {
        Ok(csrf) => csrf,
        Err(err) => {
            tracing::error!(%err, "could not create csrf token");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let blogs = match users::blogs_for(&state.pool, user.id).await {
        Ok(blogs) => blogs.into_iter().map(|blog| blog.name).collect(),
        Err(err) => {
            tracing::error!(%err, "could not load blogs");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let last_job = match jobs::latest_for_user(&state.pool, user.id).await {
        Ok(Some(job)) => {
            let saved = candidates::count(&state.pool, job.id).await.unwrap_or(0);
            Some(LastJob {
                can_review: jobs_routes::can_review(&job, saved),
                summary: jobs_routes::summarize(&job),
            })
        }
        Ok(None) => None,
        Err(err) => {
            tracing::error!(%err, "could not load latest job");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let needs_reauth = jobs_routes::reauth_needed(&state, &user).await;
    render(DashboardTemplate {
        tumblr_name: user.tumblr_name,
        csrf,
        blogs,
        last_job,
        needs_reauth,
    })
}

#[derive(Template)]
#[template(path = "privacy.html")]
pub struct PrivacyTemplate {
    pub retention_days: u32,
}

#[derive(Template)]
#[template(path = "terms.html")]
pub struct TermsTemplate;

pub async fn privacy(State(state): State<AppState>) -> Response {
    render(PrivacyTemplate {
        retention_days: state.config.retention_days,
    })
}

pub async fn terms() -> Response {
    render(TermsTemplate)
}

#[derive(Template)]
#[template(path = "error.html")]
pub struct ErrorTemplate<'a> {
    pub title: &'a str,
    pub message: &'a str,
}

/// A simple page explaining what went wrong, sent with the given status code.
pub fn error_page(status: StatusCode, title: &str, message: &str) -> Response {
    let mut response = render(ErrorTemplate { title, message });
    if response.status().is_success() {
        *response.status_mut() = status;
    }
    response
}

/// The landing page, or the dashboard for someone who is already logged in.
/// The answer to a form whose security token was missing or wrong (usually a page that was
/// open for a long time), or that could not be checked.
pub fn csrf_rejected(status: StatusCode) -> Response {
    if status == StatusCode::FORBIDDEN {
        error_page(
            status,
            "Page expired",
            "Reload the page and try again. Nothing was changed.",
        )
    } else {
        error_page(
            status,
            "Something went wrong",
            "Nothing was changed. Try again in a moment.",
        )
    }
}

pub async fn home(session: Session, State(state): State<AppState>) -> Response {
    if let Some(id) = logged_in_user_id(&session).await
        && matches!(users::find(&state.pool, id).await, Ok(Some(_)))
    {
        return Redirect::to("/dashboard").into_response();
    }
    render(HomeTemplate)
}

/// Turn any template into an HTTP response. If rendering fails (which means a bug in a
/// template), return a 500 rather than crashing.
pub fn render<T: Template>(template: T) -> Response {
    match template.render() {
        Ok(html) => Html(html).into_response(),
        Err(err) => {
            tracing::error!(%err, "template rendering failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// htmx, served from our own server (pinned to version 2.0.4) so pages work without a CDN.
pub async fn htmx_js() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        include_str!("../../static/htmx.min.js"),
    )
        .into_response()
}
