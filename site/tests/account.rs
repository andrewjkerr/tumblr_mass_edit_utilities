mod common;

use axum::Router;
use axum::extract::Path;
use axum::http::{StatusCode, header};
use axum::routing::get;
use common::*;
use serde_json::json;
use sqlx::PgPool;
use tower_sessions::Session;
use tumblr_site::auth::session;
use tumblr_site::db::jobs::{self, Job, JobKind, JobStatus};
use tumblr_site::db::{changed_items, connections, users};
use tumblr_site::jobs::queue::{self, EnqueueResult};
use tumblr_site::jobs::runner::{JobKindRunner, RunnerConfig, StepOutcome, step_once};
use tumblr_site::tumblr::types::{BlogInfo, TokenSet};
use tumblr_site::web;
use url::Url;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn test_login(session: Session, Path(id): Path<Uuid>) -> &'static str {
    session::login(&session, id).await.unwrap();
    "ok"
}

fn app(pool: PgPool, tumblr: Option<&MockServer>) -> Router {
    let config = match tumblr {
        Some(tumblr) => test_config_with(&[("TUMBLR_API_BASE", &tumblr.uri())]),
        None => test_config(),
    };
    let extra = Router::new().route("/test/login/{id}", get(test_login));
    web::build(web::routes().merge(extra), test_state_with(pool, config))
}

fn blog(name: &str) -> BlogInfo {
    BlogInfo {
        name: name.into(),
        url: format!("https://{name}.tumblr.com/"),
        primary: true,
    }
}

async fn make_user(pool: &PgPool, name: &str) -> Uuid {
    let id = users::upsert_with_blogs(pool, name, &[blog(&format!("{name}-blog"))])
        .await
        .unwrap()
        .id;
    let tokens = TokenSet {
        access_token: "access".to_string().into(),
        refresh_token: Some("refresh".to_string().into()),
        expires_in_secs: 3600,
    };
    connections::save(pool, &TEST_TOKEN_KEY, id, &tokens)
        .await
        .unwrap();
    id
}

async fn login_cookie(app: &Router, user: Uuid) -> String {
    cookie_pair(&send(app, get_req(&format!("/test/login/{user}"), None)).await)
}

async fn csrf_for(app: &Router, cookie: &str) -> String {
    let html = body_string(send(app, get_req("/dashboard", Some(cookie))).await).await;
    let marker = r#"name="csrf" value=""#;
    let start = html.find(marker).expect("dashboard has a csrf field") + marker.len();
    html[start..start + html[start..].find('"').unwrap()].to_string()
}

async fn enqueue_job(pool: &PgPool, user: Uuid) -> Job {
    let blog = "alice-blog";
    match queue::enqueue(
        pool,
        user,
        JobKind::PrivatizePosts,
        json!({"blog": blog, "dry_run": false}),
    )
    .await
    .unwrap()
    {
        EnqueueResult::Created(job) | EnqueueResult::AlreadyActive(job) => job,
    }
}

async fn status_of(pool: &PgPool, user: Uuid, job: Uuid) -> JobStatus {
    jobs::find_for_user(pool, user, job)
        .await
        .unwrap()
        .unwrap()
        .status
}

async fn post_to(app: &Router, uri: &str, cookie: &str, csrf: &str) -> StatusCode {
    send(app, post_form(uri, cookie, format!("csrf={csrf}")))
        .await
        .status()
}

// ---- cancel / pause / resume ----

/// A job runner that clicks a button on the website while its step is running, like a user
/// who presses "cancel" or "pause" while the worker is busy.
struct ClicksDuringStep {
    app: Router,
    cookie: String,
    csrf: String,
    uri: String,
}

impl JobKindRunner for ClicksDuringStep {
    async fn run_step(&self, _job: &Job) -> anyhow::Result<StepOutcome> {
        let status = post_to(&self.app, &self.uri, &self.cookie, &self.csrf).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        Ok(StepOutcome::Continue)
    }
}

#[sqlx::test]
async fn cancel_stops_running_job_before_next_step(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let job = enqueue_job(&pool, alice).await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;
    let runner = ClicksDuringStep {
        app: app.clone(),
        cookie,
        csrf,
        uri: format!("/jobs/{}/cancel", job.id),
    };

    step_once(&pool, &runner, &RunnerConfig::default())
        .await
        .unwrap();

    assert_eq!(status_of(&pool, alice, job.id).await, JobStatus::Cancelled);
    assert!(
        queue::claim_next(&pool).await.unwrap().is_none(),
        "no next step happens"
    );
}

#[sqlx::test]
async fn cancelling_a_queued_job_stops_it_straight_away(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let job = enqueue_job(&pool, alice).await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;

    let response = send(
        &app,
        post_form(
            &format!("/jobs/{}/cancel", job.id),
            &cookie,
            format!("csrf={csrf}"),
        ),
    )
    .await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("/jobs/{}", job.id).as_str()
    );
    assert_eq!(status_of(&pool, alice, job.id).await, JobStatus::Cancelled);
}

#[sqlx::test]
async fn pausing_during_a_step_keeps_the_job_paused_afterwards(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let job = enqueue_job(&pool, alice).await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;
    let runner = ClicksDuringStep {
        app: app.clone(),
        cookie,
        csrf,
        uri: format!("/jobs/{}/pause", job.id),
    };

    step_once(&pool, &runner, &RunnerConfig::default())
        .await
        .unwrap();

    assert_eq!(status_of(&pool, alice, job.id).await, JobStatus::Paused);
    assert!(queue::claim_next(&pool).await.unwrap().is_none());
}

#[sqlx::test]
async fn pause_then_resume_continues_from_cursor(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let job = enqueue_job(&pool, alice).await;
    sqlx::query("UPDATE jobs SET cursor = $2 WHERE id = $1")
        .bind(job.id)
        .bind(json!({"n": 7}))
        .execute(&pool)
        .await
        .unwrap();
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;

    assert_eq!(
        post_to(&app, &format!("/jobs/{}/pause", job.id), &cookie, &csrf).await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(status_of(&pool, alice, job.id).await, JobStatus::Paused);
    assert!(
        queue::claim_next(&pool).await.unwrap().is_none(),
        "a paused job is not picked up"
    );
    // A paused job still counts as the user's one active job.
    assert!(matches!(
        queue::enqueue(&pool, alice, JobKind::PrivatizePosts, json!({}))
            .await
            .unwrap(),
        EnqueueResult::AlreadyActive(_)
    ));

    assert_eq!(
        post_to(&app, &format!("/jobs/{}/resume", job.id), &cookie, &csrf).await,
        StatusCode::SEE_OTHER
    );
    let claimed = queue::claim_next(&pool)
        .await
        .unwrap()
        .expect("resumed job is claimable");
    assert_eq!(claimed.id, job.id);
    assert_eq!(
        claimed.cursor,
        Some(json!({"n": 7})),
        "it carries on from where it was"
    );
}

#[sqlx::test]
async fn other_users_job_cannot_be_cancelled(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let bob = make_user(&pool, "bob").await;
    let bobs_job = enqueue_job(&pool, bob).await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;

    for action in ["cancel", "pause", "resume"] {
        let status = post_to(
            &app,
            &format!("/jobs/{}/{action}", bobs_job.id),
            &cookie,
            &csrf,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{action}");
    }
    assert_eq!(status_of(&pool, bob, bobs_job.id).await, JobStatus::Queued);
    assert!(
        !jobs::find_for_user(&pool, bob, bobs_job.id)
            .await
            .unwrap()
            .unwrap()
            .cancel_requested
    );
}

#[sqlx::test]
async fn job_controls_require_a_csrf_token(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let job = enqueue_job(&pool, alice).await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    csrf_for(&app, &cookie).await;

    for action in ["cancel", "pause", "resume"] {
        let status = post_to(
            &app,
            &format!("/jobs/{}/{action}", job.id),
            &cookie,
            "wrong",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{action}");
    }
    assert_eq!(status_of(&pool, alice, job.id).await, JobStatus::Queued);
}

#[sqlx::test]
async fn job_page_offers_the_buttons_that_make_sense(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let job = enqueue_job(&pool, alice).await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let page = |app: &Router, cookie: &str| {
        let uri = format!("/jobs/{}/progress", job.id);
        let (app, cookie) = (app.clone(), cookie.to_string());
        async move { body_string(send(&app, get_req(&uri, Some(&cookie))).await).await }
    };

    let queued = page(&app, &cookie).await;
    assert!(
        queued.contains(&format!(r#"action="/jobs/{}/pause""#, job.id)),
        "{queued}"
    );
    assert!(queued.contains(&format!(r#"action="/jobs/{}/cancel""#, job.id)));
    assert!(!queued.contains("/resume"));

    queue::pause(&pool, alice, job.id).await.unwrap();
    let paused = page(&app, &cookie).await;
    assert!(paused.contains(&format!(r#"action="/jobs/{}/resume""#, job.id)));
    assert!(!paused.contains("/pause"));

    queue::cancel(&pool, alice, job.id).await.unwrap();
    let cancelled = page(&app, &cookie).await;
    assert!(
        !cancelled.contains("<form"),
        "no buttons once the job is over: {cancelled}"
    );
}

// ---- reconnect banner and re-login ----

#[sqlx::test]
async fn needs_reauth_shows_banner(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;

    let before = body_string(send(&app, get_req("/dashboard", Some(&cookie))).await).await;
    assert!(!before.contains("Reconnect Tumblr"));

    connections::mark_needs_reauth(&pool, alice).await.unwrap();
    for uri in ["/dashboard", "/blogs/alice-blog/privatize"] {
        let html = body_string(send(&app, get_req(uri, Some(&cookie))).await).await;
        assert!(html.contains("Reconnect Tumblr"), "{uri}");
        assert!(html.contains(r#"href="/auth/login""#), "{uri}");
    }
}

fn token_response() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "access_token": "access-1", "token_type": "bearer", "expires_in": 2520,
        "scope": "basic write offline_access", "refresh_token": "refresh-1"
    }))
}

#[sqlx::test]
async fn relogin_requeues_needs_reauth_jobs(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let job = enqueue_job(&pool, alice).await;
    sqlx::query("UPDATE jobs SET status = 'needs_reauth', attempts = 3 WHERE id = $1")
        .bind(job.id)
        .execute(&pool)
        .await
        .unwrap();
    connections::mark_needs_reauth(&pool, alice).await.unwrap();

    let tumblr = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v2/oauth2/token"))
        .respond_with(token_response())
        .mount(&tumblr)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/user/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response": {"user": {
            "name": "alice", "blogs": [{"name": "alice-blog", "url": "https://alice-blog.tumblr.com/", "primary": true}]}}})))
        .mount(&tumblr)
        .await;
    let app = app(pool.clone(), Some(&tumblr));

    // Log in with Tumblr again.
    let start = send(&app, get_req("/auth/login", None)).await;
    let cookie = cookie_pair(&start);
    let location = start.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string();
    let state = Url::parse(&location)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .to_string();
    let callback = send(
        &app,
        get_req(
            &format!("/auth/callback?code=c&state={state}"),
            Some(&cookie),
        ),
    )
    .await;
    assert_eq!(callback.status(), StatusCode::SEE_OTHER);

    let after = jobs::find_for_user(&pool, alice, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.status, JobStatus::Queued);
    assert_eq!(after.attempts, 0);
    assert!(!connections::needs_reauth(&pool, alice).await.unwrap());
}

// ---- delete my data ----

async fn count(pool: &PgPool, sql: &'static str, id: Uuid) -> i64 {
    sqlx::query_scalar(sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn delete_account_removes_all_user_rows(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let bob = make_user(&pool, "bob").await;
    let alices_job = enqueue_job(&pool, alice).await;
    let bobs_job = enqueue_job(&pool, bob).await;
    for job in [&alices_job, &bobs_job] {
        let mut conn = pool.acquire().await.unwrap();
        changed_items::record(
            &mut conn,
            job.id,
            "b",
            &[changed_items::ChangedItem {
                post_id: "1".into(),
                previous_state: "published".into(),
            }],
        )
        .await
        .unwrap();
    }
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;

    let response = send(
        &app,
        post_form(
            "/account/delete",
            &cookie,
            format!("csrf={csrf}&confirm=alice"),
        ),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let html = body_string(response).await;
    assert!(
        html.contains("https://www.tumblr.com/settings/apps"),
        "{html}"
    );
    for sql in [
        "SELECT count(*) FROM users WHERE id = $1",
        "SELECT count(*) FROM blogs WHERE user_id = $1",
        "SELECT count(*) FROM tumblr_connections WHERE user_id = $1",
        "SELECT count(*) FROM jobs WHERE user_id = $1",
        "SELECT count(*) FROM job_changed_items WHERE job_id = $1",
    ] {
        let id = if sql.contains("job_changed_items") {
            alices_job.id
        } else {
            alice
        };
        assert_eq!(count(&pool, sql, id).await, 0, "{sql}");
    }
    // Bob is untouched.
    assert_eq!(
        count(&pool, "SELECT count(*) FROM users WHERE id = $1", bob).await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM job_changed_items WHERE job_id = $1",
            bobs_job.id
        )
        .await,
        1
    );
    // The old session no longer works.
    let dashboard = send(&app, get_req("/dashboard", Some(&cookie))).await;
    assert_eq!(dashboard.status(), StatusCode::SEE_OTHER);
}

#[sqlx::test]
async fn delete_account_requires_typed_username(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;

    for body in [
        format!("csrf={csrf}&confirm=bob"),
        format!("csrf={csrf}&confirm="),
        format!("csrf={csrf}"),
    ] {
        let response = send(&app, post_form("/account/delete", &cookie, body)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(
        count(&pool, "SELECT count(*) FROM users WHERE id = $1", alice).await,
        1
    );
}

#[sqlx::test]
async fn delete_account_requires_csrf(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    csrf_for(&app, &cookie).await;

    let response = send(
        &app,
        post_form(
            "/account/delete",
            &cookie,
            "csrf=nope&confirm=alice".to_string(),
        ),
    )
    .await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        count(&pool, "SELECT count(*) FROM users WHERE id = $1", alice).await,
        1
    );
}

#[sqlx::test]
async fn deleting_an_account_cancels_its_job_so_a_running_step_cannot_resurrect_anything(
    pool: PgPool,
) {
    let alice = make_user(&pool, "alice").await;
    let job = enqueue_job(&pool, alice).await;
    queue::claim_next(&pool).await.unwrap(); // the job is running
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;

    send(
        &app,
        post_form(
            "/account/delete",
            &cookie,
            format!("csrf={csrf}&confirm=alice"),
        ),
    )
    .await;

    // The row is gone; a late write from the running step touches nothing and does not fail.
    queue::continue_job(&pool, job.id).await.unwrap();
    assert_eq!(
        count(&pool, "SELECT count(*) FROM jobs WHERE id = $1", job.id).await,
        0
    );
}
