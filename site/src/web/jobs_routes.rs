//! Pages and forms for starting and watching a PrivatizePosts job.

use std::sync::Arc;

use askama::Template;
use axum::extract::{Form, Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use time::OffsetDateTime;
use tower_sessions::Session;
use uuid::Uuid;

use crate::auth::csrf;
use crate::auth::session::CurrentUser;
use crate::db::jobs::{self, Job, JobKind, JobStatus};
use crate::db::users::{self, Blog};
use crate::db::{api_calls, changed_items, connections};
use crate::jobs::privatize::{PrivatizeParams, estimate};
use crate::jobs::queue::{self, EnqueueResult};
use crate::tumblr::client::{HttpTumblr, TumblrApi};
use crate::web::AppState;
use crate::web::pages::{error_page, render};

fn server_error(what: &str, err: impl std::fmt::Display) -> Response {
    tracing::error!(%err, "{what}");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

fn not_found() -> Response {
    error_page(
        StatusCode::NOT_FOUND,
        "Not found",
        "We could not find that page.",
    )
}

/// One of this user's own blogs, by name. Anyone else's blog looks exactly like a blog that
/// does not exist, so a guessed name reveals nothing.
async fn own_blog(state: &AppState, user: &CurrentUser, name: &str) -> Result<Blog, Response> {
    let blogs = users::blogs_for(&state.pool, user.id)
        .await
        .map_err(|err| server_error("could not load blogs", err))?;
    blogs
        .into_iter()
        .find(|blog| blog.name.eq_ignore_ascii_case(name.trim()))
        .ok_or_else(not_found)
}

/// A blog's avatar, fetched with the user's own Tumblr token (so private blogs work) and
/// passed on to the browser. Anything that goes wrong is a plain 404, which the dashboard turns
/// into a lock icon.
pub async fn avatar(
    user: CurrentUser,
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Response {
    let blog = match own_blog(&state, &user, &name).await {
        Ok(blog) => blog,
        Err(response) => return response,
    };
    let api = HttpTumblr::new(
        state.http.clone(),
        Arc::clone(&state.config),
        state.pool.clone(),
    );
    match api.avatar(user.id, &blog.name, 96).await {
        Ok(avatar) => {
            // A private blog keeps its picture; the page puts a lock on it.
            let private = !api.avatar_is_public(&blog.name).await;
            let mut response = (
                [
                    (header::CONTENT_TYPE, avatar.content_type),
                    // The picture is for this user only, but the browser may keep it for a day.
                    (header::CACHE_CONTROL, "private, max-age=86400".to_string()),
                    (
                        header::HeaderName::from_static("x-content-type-options"),
                        "nosniff".to_string(),
                    ),
                ],
                avatar.bytes,
            )
                .into_response();
            if private {
                response
                    .headers_mut()
                    .insert("x-blog-private", header::HeaderValue::from_static("1"));
            }
            response
        }
        Err(err) => {
            tracing::debug!(%err, blog = %blog.name, "no avatar");
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// Everything the progress fragment and the job page show about a job.
pub struct JobView {
    pub id: Uuid,
    pub blog: String,
    pub status_label: String,
    pub dry_run: bool,
    /// "14:30 UTC", when the job is queued but waiting for API budget.
    pub waiting_until: Option<String>,
    pub pages: i64,
    pub would_change: i64,
    pub changed: i64,
    pub needs_reauth: bool,
    pub last_error: Option<String>,
    /// Why the walk ended (once it has).
    pub stopped: Option<String>,
    /// Still in progress, so the page keeps polling.
    pub active: bool,
    pub can_pause: bool,
    pub can_resume: bool,
    pub can_cancel: bool,
    /// For the buttons' forms.
    pub csrf: String,
}

#[derive(Template)]
#[template(path = "job.html")]
pub struct JobTemplate {
    pub v: JobView,
    /// The user's Tumblr connection needs renewing (shows the banner at the top).
    pub needs_reauth: bool,
}

#[derive(Template)]
#[template(path = "progress.html")]
pub struct ProgressTemplate {
    pub v: JobView,
}

#[derive(Template)]
#[template(path = "privatize.html")]
pub struct PrivatizeTemplate {
    pub blog: String,
    pub csrf: String,
    pub total_posts: Option<i64>,
    pub estimate_text: Option<String>,
    pub active_job: Option<Uuid>,
    pub needs_reauth: bool,
    pub edits_enabled: bool,
}

/// The page before starting: what will happen, a rough time estimate, and the confirm form.
pub async fn privatize_form(
    user: CurrentUser,
    session: Session,
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Response {
    let blog = match own_blog(&state, &user, &name).await {
        Ok(blog) => blog,
        Err(response) => return response,
    };
    let csrf = match csrf::token(&session).await {
        Ok(csrf) => csrf,
        Err(err) => return server_error("could not create csrf token", err),
    };
    let active_job = match jobs::active_for_user(&state.pool, user.id).await {
        Ok(job) => job.map(|job| job.id),
        Err(err) => return server_error("could not load active job", err),
    };

    // Counting posts is a live call to Tumblr. If it fails the page still works, just without
    // an estimate.
    let api = HttpTumblr::new(
        state.http.clone(),
        Arc::clone(&state.config),
        state.pool.clone(),
    );
    let total_posts = match api.total_posts(user.id, &blog.name).await {
        Ok(total) => Some(total),
        Err(err) => {
            tracing::warn!(%err, "could not count posts for the estimate");
            None
        }
    };
    let used_today = api_calls::count_last_day(&state.pool, Some(user.id))
        .await
        .unwrap_or(0);
    let estimate_text =
        total_posts.map(|total| estimate(total, &state.config.call_limits, used_today).describe());

    render(PrivatizeTemplate {
        blog: blog.name,
        csrf,
        total_posts,
        estimate_text,
        active_job,
        needs_reauth: reauth_needed(&state, &user).await,
        edits_enabled: state.config.allow_edits,
    })
}

#[derive(Deserialize)]
pub struct CreateJobForm {
    #[serde(default)]
    pub csrf: String,
    #[serde(default)]
    pub blog: String,
    /// The blog name the user typed to confirm.
    #[serde(default)]
    pub confirm: String,
    #[serde(default)]
    pub tag: String,
    /// A checkbox: present (as "on") when ticked, missing otherwise.
    #[serde(default)]
    pub dry_run: Option<String>,
}

/// Start a job. If the user already has an unfinished job, nothing new is created and they are
/// sent to the existing one (this is also what a double-clicked button gets).
pub async fn create(
    user: CurrentUser,
    session: Session,
    State(state): State<AppState>,
    Form(form): Form<CreateJobForm>,
) -> Response {
    if let Err(status) = csrf::verify(&session, &form.csrf).await {
        return status.into_response();
    }
    // Ownership is checked before anything else about the form, so another user's blog is
    // a 404 whatever else was submitted.
    let blog = match own_blog(&state, &user, &form.blog).await {
        Ok(blog) => blog,
        Err(response) => return response,
    };
    if !form.confirm.trim().eq_ignore_ascii_case(&blog.name) {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Confirmation did not match",
            "Type the blog's name exactly to confirm, then try again.",
        );
    }

    let dry_run = form.dry_run.is_some();
    if !dry_run && !state.config.allow_edits {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Live edits are switched off",
            "This site is still being checked against Tumblr, so only dry runs are allowed for now.",
        );
    }

    let tag = form.tag.trim();
    let params = PrivatizeParams {
        blog: blog.name,
        tag: (!tag.is_empty()).then(|| tag.to_string()),
        before: None,
        dry_run,
    };
    let params = match serde_json::to_value(&params) {
        Ok(value) => value,
        Err(err) => return server_error("could not encode job params", err),
    };
    match queue::enqueue(&state.pool, user.id, JobKind::PrivatizePosts, params).await {
        Ok(EnqueueResult::Created(job)) | Ok(EnqueueResult::AlreadyActive(job)) => {
            Redirect::to(&format!("/jobs/{}", job.id)).into_response()
        }
        Err(err) => server_error("could not create job", err),
    }
}

/// Load the job and build what the pages show. `None` if it is not this user's job.
async fn job_view(
    state: &AppState,
    user: &CurrentUser,
    session: &Session,
    id: Uuid,
) -> Result<JobView, Response> {
    let job = jobs::find_for_user(&state.pool, user.id, id)
        .await
        .map_err(|err| server_error("could not load job", err))?
        .ok_or_else(not_found)?;
    let changed = changed_items::count(&state.pool, job.id)
        .await
        .map_err(|err| server_error("could not count changed posts", err))?;
    let csrf = csrf::token(session)
        .await
        .map_err(|err| server_error("could not create csrf token", err))?;
    Ok(view_of(&job, changed, csrf))
}

fn view_of(job: &Job, changed: i64, csrf: String) -> JobView {
    let number = |key: &str| job.progress[key].as_i64().unwrap_or(0);
    let hours_and_minutes = time::macros::format_description!("[hour]:[minute]");
    // Queued with a start time in the future means "waiting for API budget".
    let waiting_until = (job.status == JobStatus::Queued
        && job.run_after > OffsetDateTime::now_utc())
    .then(|| {
        job.run_after
            .to_offset(time::UtcOffset::UTC)
            .format(hours_and_minutes)
            .ok()
    })
    .flatten()
    .map(|time| format!("{time} UTC"));
    JobView {
        id: job.id,
        blog: job.params["blog"].as_str().unwrap_or_default().to_string(),
        status_label: job.status.as_str().replace('_', " "),
        dry_run: job.params["dry_run"].as_bool().unwrap_or(false),
        waiting_until,
        pages: number("pages"),
        would_change: number("would_change"),
        changed,
        needs_reauth: job.status == JobStatus::NeedsReauth,
        last_error: job.last_error.clone(),
        stopped: job.progress["stopped"].as_str().map(str::to_string),
        active: !job.status.is_finished(),
        can_pause: matches!(job.status, JobStatus::Queued | JobStatus::Running),
        can_resume: job.status == JobStatus::Paused,
        can_cancel: !job.status.is_finished(),
        csrf,
    }
}

pub async fn show(
    user: CurrentUser,
    session: Session,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Response {
    match job_view(&state, &user, &session, id).await {
        Ok(v) => render(JobTemplate {
            v,
            needs_reauth: reauth_needed(&state, &user).await,
        }),
        Err(response) => response,
    }
}

/// Just the progress box, fetched by htmx every few seconds.
pub async fn progress(
    user: CurrentUser,
    session: Session,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Response {
    match job_view(&state, &user, &session, id).await {
        Ok(v) => render(ProgressTemplate { v }),
        Err(response) => response,
    }
}

/// Must this user log in to Tumblr again? Used for the "Reconnect Tumblr" banner. If we cannot
/// tell, show no banner rather than a wrong one.
pub async fn reauth_needed(state: &AppState, user: &CurrentUser) -> bool {
    connections::needs_reauth(&state.pool, user.id)
        .await
        .unwrap_or_else(|err| {
            tracing::error!(%err, "could not check the Tumblr connection");
            false
        })
}

#[derive(Deserialize)]
pub struct CsrfForm {
    #[serde(default)]
    csrf: String,
}

enum Action {
    Cancel,
    Pause,
    Resume,
}

/// Cancel, pause or resume one of the user's jobs, then go back to the job page.
async fn control(
    user: CurrentUser,
    session: Session,
    state: AppState,
    id: Uuid,
    form: CsrfForm,
    action: Action,
) -> Response {
    if let Err(status) = csrf::verify(&session, &form.csrf).await {
        return status.into_response();
    }
    // Someone else's job (or none at all) is a 404 and nothing is touched.
    match jobs::find_for_user(&state.pool, user.id, id).await {
        Ok(Some(_)) => {}
        Ok(None) => return not_found(),
        Err(err) => return server_error("could not load job", err),
    }
    let result = match action {
        Action::Cancel => queue::cancel(&state.pool, user.id, id).await,
        Action::Pause => queue::pause(&state.pool, user.id, id).await,
        Action::Resume => queue::resume(&state.pool, user.id, id).await,
    };
    // `false` just means there was nothing to do (e.g. already finished): not an error.
    if let Err(err) = result {
        return server_error("could not change job", err);
    }
    Redirect::to(&format!("/jobs/{id}")).into_response()
}

pub async fn cancel(
    user: CurrentUser,
    session: Session,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Form(form): Form<CsrfForm>,
) -> Response {
    control(user, session, state, id, form, Action::Cancel).await
}

pub async fn pause(
    user: CurrentUser,
    session: Session,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Form(form): Form<CsrfForm>,
) -> Response {
    control(user, session, state, id, form, Action::Pause).await
}

pub async fn resume(
    user: CurrentUser,
    session: Session,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Form(form): Form<CsrfForm>,
) -> Response {
    control(user, session, state, id, form, Action::Resume).await
}
