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
use crate::db::{api_calls, candidates, changed_items, connections};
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
        "Page not found",
        "We couldn't find that page.",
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
    /// A finished dry run with a list of posts to go through.
    pub can_review: bool,
    /// How many posts the dry run has saved for review so far.
    pub reviewable: i64,
    /// Those posts (only loaded when they are shown).
    pub posts: Vec<ReviewPost>,
    /// Live jobs are allowed (`ALLOW_EDITS`).
    pub edits_enabled: bool,
    /// The dry run found too many posts to list.
    pub too_many: bool,
    /// An undo job (makes posts public again).
    pub is_restore: bool,
    /// A finished live job with posts that can still be made public again.
    pub can_undo: bool,
    pub undo_posts: Vec<UndoPost>,
    /// For an undo job: the posts it has made public again so far.
    pub restored_posts: Vec<UndoPost>,
    /// For the buttons' forms.
    pub csrf: String,
}

/// One row of the undo list.
pub struct UndoPost {
    pub id: String,
    pub url: String,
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
        return crate::web::pages::csrf_rejected(status);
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
            "Blog name didn't match",
            &format!(
                "Nothing was started. Type {} exactly, then try again.",
                blog.name
            ),
        );
    }

    let dry_run = form.dry_run.is_some();
    if !dry_run && !state.config.allow_edits {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Live edits are off",
            "Only dry runs work until the site owner turns live edits on. A dry run edits nothing.",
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
    let reviewable = candidates::count(&state.pool, job.id)
        .await
        .map_err(|err| server_error("could not count candidates", err))?;
    let posts = if can_review(&job, reviewable) {
        candidates::list(&state.pool, job.id)
            .await
            .map_err(|err| server_error("could not load the posts", err))?
            .into_iter()
            .map(ReviewPost::from)
            .collect()
    } else {
        Vec::new()
    };
    let mut view = view_of(&job, changed, reviewable, csrf);
    if job.kind == JobKind::RestorePosts {
        // An undo job logs nothing of its own: its count is in its progress.
        view.changed = job.progress["changed"].as_i64().unwrap_or(0);
        view.restored_posts = changed_items::restored_by(&state.pool, job.id)
            .await
            .map_err(|err| server_error("could not load the restored posts", err))?
            .into_iter()
            .map(|id| UndoPost {
                url: format!("https://{}.tumblr.com/post/{id}", view.blog),
                id,
            })
            .collect();
    }
    if can_undo_job(&job) {
        let blog = &view.blog;
        view.undo_posts = changed_items::unrestored(&state.pool, job.id)
            .await
            .map_err(|err| server_error("could not load the changed posts", err))?
            .into_iter()
            .map(|id| UndoPost {
                url: format!("https://{blog}.tumblr.com/post/{id}"),
                id,
            })
            .collect();
        view.can_undo = !view.undo_posts.is_empty();
    }
    view.posts = posts;
    view.edits_enabled = state.config.allow_edits;
    Ok(view)
}

fn view_of(job: &Job, changed: i64, reviewable: i64, csrf: String) -> JobView {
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
        status_label: status_label(job.status).to_string(),
        dry_run: job.params["dry_run"].as_bool().unwrap_or(false),
        waiting_until,
        pages: number("pages"),
        would_change: number("would_change"),
        changed,
        needs_reauth: job.status == JobStatus::NeedsReauth,
        last_error: job.last_error.clone(),
        stopped: job.progress["stopped"].as_str().map(str::to_string),
        active: !job.status.is_finished(),
        can_review: can_review(job, reviewable),
        reviewable,
        posts: Vec::new(),
        edits_enabled: false,
        too_many: job.progress["review_capped"].as_bool().unwrap_or(false),
        is_restore: job.kind == JobKind::RestorePosts,
        can_undo: false,
        undo_posts: Vec::new(),
        restored_posts: Vec::new(),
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
        return crate::web::pages::csrf_rejected(status);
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

// ---- reviewing what a dry run found ----

/// One row of the review list.
pub struct ReviewPost {
    pub id: String,
    pub url: String,
    /// Just the date part: `2020-01-02`.
    pub date: String,
    pub summary: String,
    pub tags: Vec<String>,
}

impl From<candidates::Candidate> for ReviewPost {
    fn from(c: candidates::Candidate) -> ReviewPost {
        ReviewPost {
            date: c.posted.chars().take(10).collect(),
            id: c.post_id,
            url: c.post_url,
            summary: c.summary,
            tags: c.tags,
        }
    }
}

/// A dry run of this user's (going or finished), with its saved posts. Anything else is a 404.
async fn reviewable_job(
    state: &AppState,
    user: &CurrentUser,
    id: Uuid,
) -> Result<(Job, Vec<candidates::Candidate>), Response> {
    let job = jobs::find_for_user(&state.pool, user.id, id)
        .await
        .map_err(|err| server_error("could not load job", err))?
        .ok_or_else(not_found)?;
    let posts = candidates::list(&state.pool, job.id)
        .await
        .map_err(|err| server_error("could not load the posts", err))?;
    if !can_review(&job, posts.len() as i64) {
        return Err(not_found());
    }
    Ok((job, posts))
}

/// Start a live job on exactly the posts that were left checked.
pub async fn start_reviewed(
    user: CurrentUser,
    session: Session,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    body: String,
) -> Response {
    // The form repeats the `post` field once per checked box, which the usual form reader
    // cannot handle, so the fields are read by hand.
    let mut csrf_token = String::new();
    let mut confirm = String::new();
    let mut checked = std::collections::HashSet::new();
    for (key, value) in url::form_urlencoded::parse(body.as_bytes()) {
        match key.as_ref() {
            "csrf" => csrf_token = value.into_owned(),
            "confirm" => confirm = value.into_owned(),
            "post" => {
                checked.insert(value.into_owned());
            }
            _ => {}
        }
    }
    if let Err(status) = csrf::verify(&session, &csrf_token).await {
        return crate::web::pages::csrf_rejected(status);
    }
    let (job, found) = match reviewable_job(&state, &user, id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    if job.status != JobStatus::Done {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Dry run still going",
            "Wait until it finishes, then start the change.",
        );
    }
    if !state.config.allow_edits {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Live edits are off",
            "Only dry runs work until the site owner turns live edits on. A dry run edits nothing.",
        );
    }
    let blog = job.params["blog"].as_str().unwrap_or_default().to_string();
    if !confirm.trim().eq_ignore_ascii_case(&blog) {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Blog name didn't match",
            &format!("Nothing was started. Type {blog} exactly, then try again."),
        );
    }

    // Only posts from the review count, in the order they were listed.
    let chosen: Vec<String> = found
        .into_iter()
        .map(|c| c.post_id)
        .filter(|post_id| checked.contains(post_id))
        .collect();
    if chosen.is_empty() {
        return error_page(
            StatusCode::BAD_REQUEST,
            "No posts selected",
            "Check at least one post, then try again.",
        );
    }

    let params = serde_json::json!({"blog": blog, "dry_run": false, "reviewed_from": job.id});
    let progress = serde_json::json!({
        "pending": chosen, "pages": 0, "changed": 0, "would_change": 0
    });
    match queue::enqueue_with_progress(
        &state.pool,
        user.id,
        JobKind::PrivatizePosts,
        params,
        progress,
    )
    .await
    {
        Ok(EnqueueResult::Created(job)) | Ok(EnqueueResult::AlreadyActive(job)) => {
            Redirect::to(&format!("/jobs/{}", job.id)).into_response()
        }
        Err(err) => server_error("could not start the job", err),
    }
}

/// A job's status as the person sees it.
fn status_label(status: JobStatus) -> &'static str {
    match status {
        JobStatus::NeedsReauth => "reconnect needed",
        other => other.as_str(),
    }
}

/// A live job that has stopped for good can be undone (while it still runs it is still
/// changing things).
fn can_undo_job(job: &Job) -> bool {
    job.kind == JobKind::PrivatizePosts
        && !job.params["dry_run"].as_bool().unwrap_or(false)
        && job.status.is_finished()
}

/// Make the checked posts of a finished live job public again.
pub async fn undo(
    user: CurrentUser,
    session: Session,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    body: String,
) -> Response {
    // Like the review form, the `post` field repeats, so the body is read by hand.
    let mut csrf_token = String::new();
    let mut checked = std::collections::HashSet::new();
    for (key, value) in url::form_urlencoded::parse(body.as_bytes()) {
        match key.as_ref() {
            "csrf" => csrf_token = value.into_owned(),
            "post" => {
                checked.insert(value.into_owned());
            }
            _ => {}
        }
    }
    if let Err(status) = csrf::verify(&session, &csrf_token).await {
        return crate::web::pages::csrf_rejected(status);
    }
    let job = match jobs::find_for_user(&state.pool, user.id, id).await {
        Ok(Some(job)) => job,
        Ok(None) => return not_found(),
        Err(err) => return server_error("could not load job", err),
    };
    if job.kind != JobKind::PrivatizePosts || job.params["dry_run"].as_bool().unwrap_or(false) {
        return not_found();
    }
    if !job.status.is_finished() {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Job still going",
            "Wait until it finishes, or cancel it, then undo.",
        );
    }
    if !state.config.allow_edits {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Live edits are off",
            "Undo changes posts on Tumblr, so it is off until the site owner turns live edits on.",
        );
    }
    // Only posts this job changed and that are still private.
    let chosen: Vec<String> = match changed_items::unrestored(&state.pool, job.id).await {
        Ok(logged) => logged
            .into_iter()
            .filter(|post_id| checked.contains(post_id))
            .collect(),
        Err(err) => return server_error("could not load the changed posts", err),
    };
    if chosen.is_empty() {
        return error_page(
            StatusCode::BAD_REQUEST,
            "No posts selected",
            "Check at least one post, then try again.",
        );
    }
    let blog = job.params["blog"].as_str().unwrap_or_default().to_string();
    let params = serde_json::json!({"blog": blog, "undo_of": job.id});
    let progress = serde_json::json!({
        "pending": chosen, "pages": 0, "changed": 0, "would_change": 0
    });
    match queue::enqueue_with_progress(
        &state.pool,
        user.id,
        JobKind::RestorePosts,
        params,
        progress,
    )
    .await
    {
        Ok(EnqueueResult::Created(job)) | Ok(EnqueueResult::AlreadyActive(job)) => {
            Redirect::to(&format!("/jobs/{}", job.id)).into_response()
        }
        Err(err) => server_error("could not start the undo", err),
    }
}

/// Can the user look at this job's posts? A dry run that is going, or finished, with a list
/// that is not cut short.
pub fn can_review(job: &Job, reviewable: i64) -> bool {
    job.params["dry_run"].as_bool().unwrap_or(false)
        && matches!(
            job.status,
            JobStatus::Queued | JobStatus::Running | JobStatus::Paused | JobStatus::Done
        )
        && reviewable > 0
        && !job.progress["review_capped"].as_bool().unwrap_or(false)
}

// ---- the list of jobs, and the short summary used on the dashboard ----

/// A job in a few words, for lists.
pub struct JobSummary {
    pub id: Uuid,
    pub blog: String,
    /// "Dry run" or "Live run".
    pub kind_label: &'static str,
    /// Extra pill styling, so live runs and undos stand out from dry runs.
    pub kind_class: &'static str,
    pub status_label: String,
    /// "14 posts changed" (live run) or "2 posts found" (dry run).
    pub result: String,
    /// "Jan 2, 04:28" (UTC).
    pub when: String,
}

fn posts(n: i64) -> String {
    if n == 1 {
        "1 post".to_string()
    } else {
        format!("{n} posts")
    }
}

pub fn summarize(job: &Job) -> JobSummary {
    let number = |key: &str| job.progress[key].as_i64().unwrap_or(0);
    let dry_run = job.params["dry_run"].as_bool().unwrap_or(false);
    let when = job
        .created_at
        .to_offset(time::UtcOffset::UTC)
        .format(time::macros::format_description!(
            "[month repr:short] [day padding:none], [hour]:[minute]"
        ))
        .unwrap_or_default();
    JobSummary {
        id: job.id,
        blog: job.params["blog"].as_str().unwrap_or_default().to_string(),
        kind_label: match (job.kind, dry_run) {
            (JobKind::RestorePosts, _) => "Undo",
            (_, true) => "Dry run",
            (_, false) => "Live run",
        },
        kind_class: match (job.kind, dry_run) {
            (JobKind::RestorePosts, _) => "undo",
            (_, true) => "outline",
            (_, false) => "live",
        },
        status_label: status_label(job.status).to_string(),
        result: if job.kind == JobKind::RestorePosts {
            format!("{} restored", posts(number("changed")))
        } else if dry_run {
            format!("{} found", posts(number("would_change")))
        } else {
            format!("{} changed", posts(number("changed")))
        },
        when,
    }
}

#[derive(Template)]
#[template(path = "jobs.html")]
pub struct JobsTemplate {
    pub jobs: Vec<JobSummary>,
    pub needs_reauth: bool,
}

/// How many jobs the list shows.
const JOBS_SHOWN: i64 = 100;

pub async fn list(user: CurrentUser, State(state): State<AppState>) -> Response {
    let found = match jobs::recent_for_user(&state.pool, user.id, JOBS_SHOWN).await {
        Ok(found) => found,
        Err(err) => return server_error("could not load jobs", err),
    };
    render(JobsTemplate {
        jobs: found.iter().map(summarize).collect(),
        needs_reauth: reauth_needed(&state, &user).await,
    })
}
