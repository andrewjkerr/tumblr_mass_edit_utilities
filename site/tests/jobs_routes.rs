mod common;

use axum::Router;
use axum::extract::Path;
use axum::http::{StatusCode, header};
use axum::routing::get;
use common::*;
use serde_json::json;
use sqlx::PgPool;
use time::OffsetDateTime;
use tower_sessions::Session;
use tumblr_site::auth::session;
use tumblr_site::db::candidates::{self, Candidate};
use tumblr_site::db::jobs::{self, JobKind};
use tumblr_site::db::{connections, users};
use tumblr_site::jobs::queue::{self, EnqueueResult};
use tumblr_site::tumblr::types::{BlogInfo, TokenSet};
use tumblr_site::web;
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

async fn make_user(pool: &PgPool, name: &str, blog_name: &str) -> Uuid {
    users::upsert_with_blogs(pool, name, &[blog(blog_name)])
        .await
        .unwrap()
        .id
}

async fn login_cookie(app: &Router, user: Uuid) -> String {
    cookie_pair(&send(app, get_req(&format!("/test/login/{user}"), None)).await)
}

/// The CSRF token the dashboard puts in its logout form.
async fn csrf_for(app: &Router, cookie: &str) -> String {
    let html = body_string(send(app, get_req("/dashboard", Some(cookie))).await).await;
    let marker = r#"name="csrf" value=""#;
    let start = html.find(marker).expect("dashboard has a csrf field") + marker.len();
    html[start..start + html[start..].find('"').unwrap()].to_string()
}

fn form(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(k, v)| format!("{k}={}", v.replace(' ', "+")))
        .collect::<Vec<_>>()
        .join("&")
}

async fn job_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM jobs")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn dashboard_lists_blogs_with_a_link_to_start_a_job(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let html = body_string(send(&app, get_req("/dashboard", Some(&cookie))).await).await;

    assert!(html.contains("/blogs/alice-blog/privatize"), "{html}");
}

#[sqlx::test]
async fn each_blog_on_the_dashboard_shows_its_avatar(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let html = body_string(send(&app, get_req("/dashboard", Some(&cookie))).await).await;

    assert!(
        html.contains(r#"data-src="/blogs/alice-blog/avatar""#),
        "{html}"
    );
    // Private blogs have no public avatar; a failed image turns into a lock.
    assert!(html.contains("classList.add('locked')"), "{html}");
    assert!(html.contains(".avatar.locked::after"), "{html}");
    // Private blogs keep their picture and get a lock badge on top of it.
    assert!(html.contains("classList.add('private')"), "{html}");
    assert!(html.contains(".avatar.private::after"), "{html}");
}

#[sqlx::test]
async fn create_job_requires_typed_blog_name_to_match(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;

    let wrong = send(
        &app,
        post_form(
            "/jobs",
            &cookie,
            form(&[
                ("csrf", &csrf),
                ("blog", "alice-blog"),
                ("confirm", "something-else"),
            ]),
        ),
    )
    .await;
    assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
    assert_eq!(job_count(&pool).await, 0);

    let right = send(
        &app,
        post_form(
            "/jobs",
            &cookie,
            form(&[
                ("csrf", &csrf),
                ("blog", "alice-blog"),
                ("confirm", "alice-blog"),
            ]),
        ),
    )
    .await;
    assert_eq!(right.status(), StatusCode::SEE_OTHER);
    let job = jobs::latest_for_user(&pool, alice).await.unwrap().unwrap();
    assert_eq!(
        right.headers()[header::LOCATION],
        format!("/jobs/{}", job.id).as_str()
    );
    assert_eq!(job.params["blog"], "alice-blog");
    assert_eq!(job.params["dry_run"], false);
}

#[sqlx::test]
async fn create_job_saves_the_tag_and_dry_run_choices(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;

    send(
        &app,
        post_form(
            "/jobs",
            &cookie,
            form(&[
                ("csrf", &csrf),
                ("blog", "alice-blog"),
                ("confirm", "alice-blog"),
                ("tag", "old stuff"),
                ("dry_run", "on"),
            ]),
        ),
    )
    .await;

    let job = jobs::latest_for_user(&pool, alice).await.unwrap().unwrap();
    assert_eq!(job.params["tag"], "old stuff");
    assert_eq!(job.params["dry_run"], true);
}

#[sqlx::test]
async fn create_job_for_blog_not_owned_is_404(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    make_user(&pool, "bob", "bob-blog").await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;

    // Even with the right "confirmation", someone else's blog is not found.
    let response = send(
        &app,
        post_form(
            "/jobs",
            &cookie,
            form(&[
                ("csrf", &csrf),
                ("blog", "bob-blog"),
                ("confirm", "bob-blog"),
            ]),
        ),
    )
    .await;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(job_count(&pool).await, 0);
}

#[sqlx::test]
async fn post_without_csrf_is_403(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    csrf_for(&app, &cookie).await; // make sure the session has a token

    let none = send(
        &app,
        post_form(
            "/jobs",
            &cookie,
            form(&[("blog", "alice-blog"), ("confirm", "alice-blog")]),
        ),
    )
    .await;
    let wrong = send(
        &app,
        post_form(
            "/jobs",
            &cookie,
            form(&[
                ("csrf", "nope"),
                ("blog", "alice-blog"),
                ("confirm", "alice-blog"),
            ]),
        ),
    )
    .await;

    assert_eq!(none.status(), StatusCode::FORBIDDEN);
    assert_eq!(wrong.status(), StatusCode::FORBIDDEN);
    assert_eq!(job_count(&pool).await, 0);
}

#[sqlx::test]
async fn double_post_creates_one_job(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;
    let body = form(&[
        ("csrf", &csrf),
        ("blog", "alice-blog"),
        ("confirm", "alice-blog"),
    ]);

    let (first, second) = tokio::join!(
        send(&app, post_form("/jobs", &cookie, body.clone())),
        send(&app, post_form("/jobs", &cookie, body.clone())),
    );

    assert_eq!(job_count(&pool).await, 1);
    // Both requests end up looking at the same job.
    assert_eq!(first.status(), StatusCode::SEE_OTHER);
    assert_eq!(second.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        first.headers()[header::LOCATION],
        second.headers()[header::LOCATION]
    );
}

async fn create_job_for(pool: &PgPool, user: Uuid, blog: &str) -> Uuid {
    match queue::enqueue(
        pool,
        user,
        JobKind::PrivatizePosts,
        json!({"blog": blog, "dry_run": false}),
    )
    .await
    .unwrap()
    {
        EnqueueResult::Created(job) => job.id,
        EnqueueResult::AlreadyActive(job) => job.id,
    }
}

#[sqlx::test]
async fn view_other_users_job_is_404(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let bob = make_user(&pool, "bob", "bob-blog").await;
    let bobs_job = create_job_for(&pool, bob, "bob-blog").await;
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let page = send(&app, get_req(&format!("/jobs/{bobs_job}"), Some(&cookie))).await;
    let fragment = send(
        &app,
        get_req(&format!("/jobs/{bobs_job}/progress"), Some(&cookie)),
    )
    .await;
    let missing = send(
        &app,
        get_req(&format!("/jobs/{}", Uuid::new_v4()), Some(&cookie)),
    )
    .await;

    assert_eq!(page.status(), StatusCode::NOT_FOUND);
    assert_eq!(fragment.status(), StatusCode::NOT_FOUND);
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn own_job_page_shows_progress_and_polls_while_active(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let job = create_job_for(&pool, alice, "alice-blog").await;
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let html = body_string(send(&app, get_req(&format!("/jobs/{job}"), Some(&cookie))).await).await;

    assert!(html.contains("alice-blog"));
    assert!(
        html.contains(&format!(r#"hx-get="/jobs/{job}/progress""#)),
        "{html}"
    );
    assert!(html.contains("every 3s"));
}

#[sqlx::test]
async fn progress_fragment_stops_polling_once_the_job_is_finished(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let job = create_job_for(&pool, alice, "alice-blog").await;
    queue::finish(&pool, job, jobs::JobStatus::Done, None)
        .await
        .unwrap();
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let html = body_string(
        send(
            &app,
            get_req(&format!("/jobs/{job}/progress"), Some(&cookie)),
        )
        .await,
    )
    .await;

    assert!(!html.contains("hx-trigger"), "{html}");
    assert!(html.contains("done"));
}

#[sqlx::test]
async fn progress_fragment_shows_waiting_message_when_budget_exhausted(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let job = create_job_for(&pool, alice, "alice-blog").await;
    sqlx::query("UPDATE jobs SET run_after = $2 WHERE id = $1")
        .bind(job)
        .bind(OffsetDateTime::now_utc() + time::Duration::hours(2))
        .execute(&pool)
        .await
        .unwrap();
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let html = body_string(
        send(
            &app,
            get_req(&format!("/jobs/{job}/progress"), Some(&cookie)),
        )
        .await,
    )
    .await;

    assert!(
        html.contains("Waiting for room under Tumblr's limits"),
        "{html}"
    );
    assert!(html.contains("UTC"));
}

#[sqlx::test]
async fn a_queued_job_that_is_due_shows_no_waiting_message(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let job = create_job_for(&pool, alice, "alice-blog").await;
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let html = body_string(
        send(
            &app,
            get_req(&format!("/jobs/{job}/progress"), Some(&cookie)),
        )
        .await,
    )
    .await;

    assert!(!html.contains("Waiting for room under"));
}

#[sqlx::test]
async fn needs_reauth_job_shows_a_reconnect_prompt(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let job = create_job_for(&pool, alice, "alice-blog").await;
    sqlx::query("UPDATE jobs SET status = 'needs_reauth' WHERE id = $1")
        .bind(job)
        .execute(&pool)
        .await
        .unwrap();
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let html = body_string(
        send(
            &app,
            get_req(&format!("/jobs/{job}/progress"), Some(&cookie)),
        )
        .await,
    )
    .await;

    assert!(html.contains("/auth/login"));
}

// ---- the estimate page ----

async fn store_tokens(pool: &PgPool, user: Uuid) {
    let tokens = TokenSet {
        access_token: "access".to_string().into(),
        refresh_token: Some("refresh".to_string().into()),
        expires_in_secs: 3600,
    };
    connections::save(pool, &TEST_TOKEN_KEY, user, &tokens)
        .await
        .unwrap();
}

#[sqlx::test]
async fn estimate_page_shows_post_count_a_labelled_estimate_and_the_warning(pool: PgPool) {
    let tumblr = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/blog/alice-blog.tumblr.com/posts"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"response": {"posts": [], "total_posts": 4321}})),
        )
        .mount(&tumblr)
        .await;
    let alice = make_user(&pool, "alice", "alice-blog").await;
    store_tokens(&pool, alice).await;
    let app = app(pool, Some(&tumblr));
    let cookie = login_cookie(&app, alice).await;

    let response = send(&app, get_req("/blogs/alice-blog/privatize", Some(&cookie))).await;

    assert_eq!(response.status(), StatusCode::OK);
    let html = body_string(response).await;
    assert!(html.contains("4321"), "{html}");
    assert!(html.contains("Estimated time"), "{html}");
    assert!(html.contains("Posts become private"), "{html}");
    assert!(!html.contains("no undo"), "{html}");
    assert!(html.contains(r#"action="/jobs""#));
}

#[sqlx::test]
async fn estimate_page_still_works_when_tumblr_cannot_be_reached(pool: PgPool) {
    let tumblr = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(502).set_body_string("<html>Bad Gateway</html>"))
        .mount(&tumblr)
        .await;
    let alice = make_user(&pool, "alice", "alice-blog").await;
    store_tokens(&pool, alice).await;
    let app = app(pool, Some(&tumblr));
    let cookie = login_cookie(&app, alice).await;

    let response = send(&app, get_req("/blogs/alice-blog/privatize", Some(&cookie))).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert!(body_string(response).await.contains("no time estimate"));
}

#[sqlx::test]
async fn estimate_page_for_blog_not_owned_is_404(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    make_user(&pool, "bob", "bob-blog").await;
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let response = send(&app, get_req("/blogs/bob-blog/privatize", Some(&cookie))).await;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn job_pages_redirect_anonymous_visitors_to_home(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let job = create_job_for(&pool, alice, "alice-blog").await;
    let app = app(pool, None);

    for uri in [
        format!("/jobs/{job}"),
        format!("/jobs/{job}/progress"),
        "/blogs/alice-blog/privatize".to_string(),
    ] {
        let response = send(&app, get_req(&uri, None)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{uri}");
        assert_eq!(response.headers()[header::LOCATION], "/");
    }
}

#[sqlx::test]
async fn live_jobs_are_refused_while_edits_are_switched_off_but_dry_runs_are_fine(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let config = test_config_with(&[("ALLOW_EDITS", "false")]);
    let extra = Router::new().route("/test/login/{id}", get(test_login));
    let app = web::build(
        web::routes().merge(extra),
        test_state_with(pool.clone(), config),
    );
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;

    let live = send(
        &app,
        post_form(
            "/jobs",
            &cookie,
            form(&[
                ("csrf", &csrf),
                ("blog", "alice-blog"),
                ("confirm", "alice-blog"),
            ]),
        ),
    )
    .await;
    assert_eq!(live.status(), StatusCode::BAD_REQUEST);
    assert_eq!(job_count(&pool).await, 0);

    let dry = send(
        &app,
        post_form(
            "/jobs",
            &cookie,
            form(&[
                ("csrf", &csrf),
                ("blog", "alice-blog"),
                ("confirm", "alice-blog"),
                ("dry_run", "on"),
            ]),
        ),
    )
    .await;
    assert_eq!(dry.status(), StatusCode::SEE_OTHER);
    assert_eq!(job_count(&pool).await, 1);
}

// ---- avatars, fetched with the user's own token so private blogs work ----

const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 1, 2, 3];

async fn raw_body(response: axum::http::Response<axum::body::Body>) -> Vec<u8> {
    use http_body_util::BodyExt;
    response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec()
}

#[sqlx::test]
async fn the_avatar_is_fetched_with_the_users_token_and_passed_on(pool: PgPool) {
    let tumblr = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/blog/alice-blog.tumblr.com/avatar/96"))
        .and(wiremock::matchers::header("authorization", "Bearer access"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(PNG, "image/png"))
        .expect(1)
        .mount(&tumblr)
        .await;
    let alice = make_user(&pool, "alice", "alice-blog").await;
    store_tokens(&pool, alice).await;
    let app = app(pool, Some(&tumblr));
    let cookie = login_cookie(&app, alice).await;

    let response = send(&app, get_req("/blogs/alice-blog/avatar", Some(&cookie))).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
    assert!(
        response.headers()[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("private")
    );
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert_eq!(raw_body(response).await, PNG);
}

#[sqlx::test]
async fn another_users_blog_avatar_is_not_found_and_tumblr_is_not_asked(pool: PgPool) {
    let tumblr = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(PNG, "image/png"))
        .expect(0)
        .mount(&tumblr)
        .await;
    make_user(&pool, "alice", "alice-blog").await;
    let bob = make_user(&pool, "bob", "bob-blog").await;
    store_tokens(&pool, bob).await;
    let app = app(pool, Some(&tumblr));
    let cookie = login_cookie(&app, bob).await;

    let response = send(&app, get_req("/blogs/alice-blog/avatar", Some(&cookie))).await;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn an_answer_that_is_not_an_image_is_never_passed_on(pool: PgPool) {
    let tumblr = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("<script>alert(1)</script>", "text/html"),
        )
        .mount(&tumblr)
        .await;
    let alice = make_user(&pool, "alice", "alice-blog").await;
    store_tokens(&pool, alice).await;
    let app = app(pool, Some(&tumblr));
    let cookie = login_cookie(&app, alice).await;

    let response = send(&app, get_req("/blogs/alice-blog/avatar", Some(&cookie))).await;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn a_tumblr_error_for_the_avatar_is_a_plain_not_found(pool: PgPool) {
    let tumblr = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(420))
        .mount(&tumblr)
        .await;
    let alice = make_user(&pool, "alice", "alice-blog").await;
    store_tokens(&pool, alice).await;
    let app = app(pool, Some(&tumblr));
    let cookie = login_cookie(&app, alice).await;

    let response = send(&app, get_req("/blogs/alice-blog/avatar", Some(&cookie))).await;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn the_avatar_needs_a_login(pool: PgPool) {
    let app = app(pool, None);

    let response = send(&app, get_req("/blogs/alice-blog/avatar", None)).await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}

/// Tumblr answers a request that carries a token with the picture, and one that does not
/// (`public`) with the picture only if the blog is public.
async fn mount_avatar(tumblr: &MockServer, public: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path("/v2/blog/alice-blog.tumblr.com/avatar/96"))
        .and(wiremock::matchers::header("authorization", "Bearer access"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(PNG, "image/png"))
        .with_priority(1)
        .mount(tumblr)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/blog/alice-blog.tumblr.com/avatar/96"))
        .respond_with(public)
        .with_priority(5)
        .mount(tumblr)
        .await;
}

#[sqlx::test]
async fn a_blog_whose_public_avatar_is_refused_is_marked_private(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_avatar(&tumblr, ResponseTemplate::new(420)).await;
    let alice = make_user(&pool, "alice", "alice-blog").await;
    store_tokens(&pool, alice).await;
    let app = app(pool, Some(&tumblr));
    let cookie = login_cookie(&app, alice).await;

    let response = send(&app, get_req("/blogs/alice-blog/avatar", Some(&cookie))).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-blog-private"], "1");
    assert_eq!(raw_body(response).await, PNG);
}

#[sqlx::test]
async fn a_blog_with_a_public_avatar_is_not_marked_private(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_avatar(
        &tumblr,
        ResponseTemplate::new(200).set_body_raw(PNG, "image/png"),
    )
    .await;
    let alice = make_user(&pool, "alice", "alice-blog").await;
    store_tokens(&pool, alice).await;
    let app = app(pool, Some(&tumblr));
    let cookie = login_cookie(&app, alice).await;

    let response = send(&app, get_req("/blogs/alice-blog/avatar", Some(&cookie))).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get("x-blog-private").is_none());
}

// ---- reviewing what a dry run found, and running on exactly the checked posts ----

fn candidate(id: &str) -> Candidate {
    Candidate {
        post_id: id.into(),
        post_url: format!("https://alice-blog.tumblr.com/post/{id}"),
        posted: "2020-01-02 12:00:00 GMT".into(),
        summary: format!("words of post {id}"),
        tags: vec!["personal".into()],
    }
}

/// A finished dry run on alice's blog that found `ids`.
async fn finished_dry_run(pool: &PgPool, user: Uuid, status: &str, ids: &[&str]) -> Uuid {
    let job: Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (user_id, kind, params, status, progress)
         VALUES ($1, 'privatize_posts', $2, $3, '{\"pages\": 1}') RETURNING id",
    )
    .bind(user)
    .bind(json!({"blog": "alice-blog", "dry_run": true}))
    .bind(status)
    .fetch_one(pool)
    .await
    .unwrap();
    let items: Vec<Candidate> = ids.iter().map(|id| candidate(id)).collect();
    let mut conn = pool.acquire().await.unwrap();
    candidates::insert(&mut conn, job, &items).await.unwrap();
    job
}

async fn pending_of_newest_live_job(pool: &PgPool) -> Vec<String> {
    let progress: serde_json::Value = sqlx::query_scalar(
        "SELECT progress FROM jobs WHERE params->>'dry_run' = 'false' ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    serde_json::from_value(progress["pending"].clone()).unwrap()
}

#[sqlx::test]
async fn the_job_page_lists_the_posts_all_checked_with_their_summary_and_link(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let dry = finished_dry_run(&pool, alice, "done", &["11", "22"]).await;
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let response = send(&app, get_req(&format!("/jobs/{dry}"), Some(&cookie))).await;

    assert_eq!(response.status(), StatusCode::OK);
    let html = body_string(response).await;
    for id in ["11", "22"] {
        assert!(
            html.contains(&format!(r#"name="post" value="{id}" checked"#)),
            "{html}"
        );
        assert!(html.contains(&format!("words of post {id}")), "{html}");
        assert!(
            html.contains(&format!("https://alice-blog.tumblr.com/post/{id}")),
            "{html}"
        );
    }
    assert!(html.contains("personal"), "{html}");
    assert!(
        html.contains(&format!(r#"action="/jobs/{dry}/review""#)),
        "{html}"
    );
}

#[sqlx::test]
async fn someone_elses_posts_are_not_shown_or_startable(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let bob = make_user(&pool, "bob", "bob-blog").await;
    let dry = finished_dry_run(&pool, alice, "done", &["11"]).await;
    let app = app(pool, None);
    let cookie = login_cookie(&app, bob).await;
    let csrf = csrf_for(&app, &cookie).await;

    let page = send(&app, get_req(&format!("/jobs/{dry}"), Some(&cookie))).await;
    let start = send(
        &app,
        post_form(
            &format!("/jobs/{dry}/review"),
            &cookie,
            form(&[("csrf", &csrf), ("confirm", "alice-blog"), ("post", "11")]),
        ),
    )
    .await;

    assert_eq!(page.status(), StatusCode::NOT_FOUND);
    assert_eq!(start.status(), StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn a_dry_run_still_running_lists_what_it_found_but_cannot_be_started(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let dry = finished_dry_run(&pool, alice, "running", &["11"]).await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;
    let before = job_count(&pool).await;

    let html = body_string(send(&app, get_req(&format!("/jobs/{dry}"), Some(&cookie))).await).await;
    assert!(html.contains("found so far"), "{html}");
    assert!(html.contains("words of post 11"), "{html}");
    assert!(
        !html.contains(r#"name="post""#),
        "no checkboxes until it has finished: {html}"
    );

    let start = send(
        &app,
        post_form(
            &format!("/jobs/{dry}/review"),
            &cookie,
            form(&[("csrf", &csrf), ("confirm", "alice-blog"), ("post", "11")]),
        ),
    )
    .await;
    assert_eq!(start.status(), StatusCode::BAD_REQUEST);
    assert_eq!(job_count(&pool).await, before);
}

#[sqlx::test]
async fn the_progress_box_lists_the_posts_found_so_far_while_it_runs(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let dry = finished_dry_run(&pool, alice, "running", &["11", "22"]).await;
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let html = body_string(
        send(
            &app,
            get_req(&format!("/jobs/{dry}/progress"), Some(&cookie)),
        )
        .await,
    )
    .await;

    assert!(html.contains("2 posts found so far"), "{html}");
    assert!(html.contains("words of post 22"), "{html}");
    assert!(html.contains("every 3s"), "it keeps polling: {html}");
}

#[sqlx::test]
async fn home_sends_a_logged_in_user_to_the_dashboard(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let logged_in = send(&app, get_req("/", Some(&cookie))).await;
    let anonymous = send(&app, get_req("/", None)).await;

    assert_eq!(logged_in.status(), StatusCode::SEE_OTHER);
    assert_eq!(logged_in.headers()[header::LOCATION], "/dashboard");
    assert_eq!(anonymous.status(), StatusCode::OK);
}

#[sqlx::test]
async fn the_dashboard_shows_the_last_job_with_details_and_a_link_to_all_jobs(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let dry = finished_dry_run(&pool, alice, "done", &["11", "22"]).await;
    sqlx::query("UPDATE jobs SET progress = '{\"pages\": 1, \"would_change\": 2}' WHERE id = $1")
        .bind(dry)
        .execute(&pool)
        .await
        .unwrap();
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let html = body_string(send(&app, get_req("/dashboard", Some(&cookie))).await).await;

    assert!(html.contains("Last job"), "{html}");
    assert!(html.contains("Dry run"), "{html}");
    assert!(html.contains("2 posts found"), "{html}");
    assert!(html.contains(&format!("/jobs/{dry}\"")), "{html}");
    assert!(html.contains(">Review<"), "{html}");
    assert!(html.contains(r#"href="/jobs""#), "{html}");
}

#[sqlx::test]
async fn the_jobs_page_lists_only_my_jobs_newest_first(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let bob = make_user(&pool, "bob", "bob-blog").await;
    let older = finished_dry_run(&pool, alice, "done", &["1"]).await;
    sqlx::query("UPDATE jobs SET created_at = now() - interval '1 day' WHERE id = $1")
        .bind(older)
        .execute(&pool)
        .await
        .unwrap();
    let newer = finished_dry_run(&pool, alice, "failed", &["2"]).await;
    let others = finished_dry_run(&pool, bob, "done", &["3"]).await;
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let response = send(&app, get_req("/jobs", Some(&cookie))).await;

    assert_eq!(response.status(), StatusCode::OK);
    let html = body_string(response).await;
    let newer_at = html.find(&format!("/jobs/{newer}\"")).expect("newer job");
    let older_at = html.find(&format!("/jobs/{older}\"")).expect("older job");
    assert!(newer_at < older_at, "newest first");
    assert!(!html.contains(&others.to_string()), "{html}");
}

#[sqlx::test]
async fn the_jobs_page_needs_a_login(pool: PgPool) {
    let app = app(pool, None);

    let response = send(&app, get_req("/jobs", None)).await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}
#[sqlx::test]
async fn submitting_the_review_starts_a_live_job_for_exactly_the_checked_posts(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let dry = finished_dry_run(&pool, alice, "done", &["11", "22", "33"]).await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;

    let response = send(
        &app,
        post_form(
            &format!("/jobs/{dry}/review"),
            &cookie,
            form(&[
                ("csrf", &csrf),
                ("confirm", "alice-blog"),
                ("post", "11"),
                ("post", "33"),
            ]),
        ),
    )
    .await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(pending_of_newest_live_job(&pool).await, vec!["11", "33"]);
}

#[sqlx::test]
async fn ids_that_were_not_in_the_review_are_ignored(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let dry = finished_dry_run(&pool, alice, "done", &["11"]).await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;

    send(
        &app,
        post_form(
            &format!("/jobs/{dry}/review"),
            &cookie,
            form(&[
                ("csrf", &csrf),
                ("confirm", "alice-blog"),
                ("post", "11"),
                ("post", "999"),
            ]),
        ),
    )
    .await;

    assert_eq!(pending_of_newest_live_job(&pool).await, vec!["11"]);
}

#[sqlx::test]
async fn a_review_with_nothing_checked_wrong_confirmation_or_bad_csrf_starts_nothing(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let dry = finished_dry_run(&pool, alice, "done", &["11"]).await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;
    let before = job_count(&pool).await;
    let path = format!("/jobs/{dry}/review");

    let nothing = send(
        &app,
        post_form(
            &path,
            &cookie,
            form(&[("csrf", &csrf), ("confirm", "alice-blog")]),
        ),
    )
    .await;
    let wrong_name = send(
        &app,
        post_form(
            &path,
            &cookie,
            form(&[("csrf", &csrf), ("confirm", "nope"), ("post", "11")]),
        ),
    )
    .await;
    let bad_csrf = send(
        &app,
        post_form(
            &path,
            &cookie,
            form(&[("csrf", "wrong"), ("confirm", "alice-blog"), ("post", "11")]),
        ),
    )
    .await;

    assert_eq!(nothing.status(), StatusCode::BAD_REQUEST);
    assert_eq!(wrong_name.status(), StatusCode::BAD_REQUEST);
    assert_eq!(bad_csrf.status(), StatusCode::FORBIDDEN);
    assert_eq!(job_count(&pool).await, before);
}

#[sqlx::test]
async fn a_review_cannot_start_a_live_job_while_edits_are_switched_off(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let dry = finished_dry_run(&pool, alice, "done", &["11"]).await;
    let config = test_config_with(&[("ALLOW_EDITS", "false")]);
    let extra = Router::new().route("/test/login/{id}", get(test_login));
    let app = web::build(
        web::routes().merge(extra),
        test_state_with(pool.clone(), config),
    );
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;
    let before = job_count(&pool).await;

    let response = send(
        &app,
        post_form(
            &format!("/jobs/{dry}/review"),
            &cookie,
            form(&[("csrf", &csrf), ("confirm", "alice-blog"), ("post", "11")]),
        ),
    )
    .await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(job_count(&pool).await, before);
}

#[sqlx::test]
async fn a_finished_dry_run_shows_its_posts_and_one_with_nothing_found_does_not(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let with_posts = finished_dry_run(&pool, alice, "done", &["11"]).await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let progress = format!("/jobs/{with_posts}/progress");

    let html = body_string(send(&app, get_req(&progress, Some(&cookie))).await).await;
    assert!(html.contains(r#"name="post" value="11" checked"#), "{html}");
    assert!(!html.contains("every 3s"), "a finished job stops polling");

    sqlx::query("DELETE FROM job_candidates")
        .execute(&pool)
        .await
        .unwrap();
    let html = body_string(send(&app, get_req(&progress, Some(&cookie))).await).await;
    assert!(!html.contains(r#"name="post""#), "{html}");
}

#[sqlx::test]
async fn a_form_with_a_wrong_security_token_says_the_page_expired(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let response = send(
        &app,
        post_form(
            "/jobs",
            &cookie,
            form(&[
                ("csrf", "stale"),
                ("blog", "alice-blog"),
                ("confirm", "alice-blog"),
            ]),
        ),
    )
    .await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let html = body_string(response).await;
    assert!(html.contains("Page expired"), "{html}");
    assert!(html.contains("Reload the page"), "{html}");
    assert!(html.contains("Nothing was changed"), "{html}");
}

#[sqlx::test]
async fn a_blog_name_mismatch_says_what_to_type_and_that_nothing_started(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;

    let response = send(
        &app,
        post_form(
            "/jobs",
            &cookie,
            form(&[("csrf", &csrf), ("blog", "alice-blog"), ("confirm", "oops")]),
        ),
    )
    .await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let html = body_string(response).await;
    assert!(html.contains("Nothing was started"), "{html}");
    assert!(html.contains("Type alice-blog exactly"), "{html}");
    assert_eq!(job_count(&pool).await, 0);
}

// ---- undoing a live job ----

/// A live job that changed these posts (and logged them), in the given status.
async fn live_job_that_changed(pool: &PgPool, user: Uuid, status: &str, ids: &[&str]) -> Uuid {
    let job: Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (user_id, kind, params, status, progress)
         VALUES ($1, 'privatize_posts', $2, $3, '{\"pages\": 1}') RETURNING id",
    )
    .bind(user)
    .bind(json!({"blog": "alice-blog", "dry_run": false}))
    .bind(status)
    .fetch_one(pool)
    .await
    .unwrap();
    for id in ids {
        sqlx::query(
            "INSERT INTO job_changed_items (job_id, blog, post_id, previous_state)
             VALUES ($1, 'alice-blog', $2, 'published')",
        )
        .bind(job)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }
    job
}

async fn newest_restore_job(pool: &PgPool) -> Option<(serde_json::Value, serde_json::Value)> {
    sqlx::query_as::<_, (serde_json::Value, serde_json::Value)>(
        "SELECT params, progress FROM jobs WHERE kind = 'restore_posts' ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .unwrap()
}

#[sqlx::test]
async fn a_finished_live_job_lists_what_it_changed_with_an_undo_form(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let live = live_job_that_changed(&pool, alice, "done", &["11", "22"]).await;
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let html =
        body_string(send(&app, get_req(&format!("/jobs/{live}"), Some(&cookie))).await).await;

    for id in ["11", "22"] {
        assert!(
            html.contains(&format!(r#"name="post" value="{id}" checked"#)),
            "{html}"
        );
        assert!(
            html.contains(&format!("https://alice-blog.tumblr.com/post/{id}")),
            "{html}"
        );
    }
    assert!(
        html.contains(&format!(r#"action="/jobs/{live}/undo""#)),
        "{html}"
    );
    assert!(html.contains("Undo selected"), "{html}");
}

#[sqlx::test]
async fn a_live_job_that_is_still_going_offers_no_undo(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let live = live_job_that_changed(&pool, alice, "running", &["11"]).await;
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let html =
        body_string(send(&app, get_req(&format!("/jobs/{live}"), Some(&cookie))).await).await;

    assert!(!html.contains("/undo"), "{html}");
}

#[sqlx::test]
async fn posts_already_restored_are_not_offered_again(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let live = live_job_that_changed(&pool, alice, "done", &["11", "22"]).await;
    sqlx::query("UPDATE job_changed_items SET restored_at = now() WHERE post_id = '11'")
        .execute(&pool)
        .await
        .unwrap();
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let html =
        body_string(send(&app, get_req(&format!("/jobs/{live}"), Some(&cookie))).await).await;

    assert!(!html.contains(r#"value="11""#), "{html}");
    assert!(html.contains(r#"value="22""#), "{html}");
}

#[sqlx::test]
async fn submitting_undo_starts_a_restore_job_for_exactly_the_checked_posts(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let live = live_job_that_changed(&pool, alice, "done", &["11", "22", "33"]).await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;

    let response = send(
        &app,
        post_form(
            &format!("/jobs/{live}/undo"),
            &cookie,
            form(&[
                ("csrf", &csrf),
                ("post", "11"),
                ("post", "33"),
                ("post", "999"),
            ]),
        ),
    )
    .await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let (params, progress) = newest_restore_job(&pool).await.expect("a restore job");
    assert_eq!(params["blog"], "alice-blog");
    assert_eq!(params["undo_of"], live.to_string());
    assert_eq!(progress["pending"], json!(["11", "33"]));
}

#[sqlx::test]
async fn undo_with_nothing_checked_bad_csrf_or_edits_off_starts_nothing(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let live = live_job_that_changed(&pool, alice, "done", &["11"]).await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, alice).await;
    let csrf = csrf_for(&app, &cookie).await;
    let url = format!("/jobs/{live}/undo");

    let none = send(&app, post_form(&url, &cookie, form(&[("csrf", &csrf)]))).await;
    let stale = send(
        &app,
        post_form(&url, &cookie, form(&[("csrf", "stale"), ("post", "11")])),
    )
    .await;
    assert_eq!(none.status(), StatusCode::BAD_REQUEST);
    assert_eq!(stale.status(), StatusCode::FORBIDDEN);

    let config = test_config_with(&[("ALLOW_EDITS", "false")]);
    let extra = Router::new().route("/test/login/{id}", get(test_login));
    let off = web::build(
        web::routes().merge(extra),
        test_state_with(pool.clone(), config),
    );
    let cookie = login_cookie(&off, alice).await;
    let csrf = csrf_for(&off, &cookie).await;
    let response = send(
        &off,
        post_form(&url, &cookie, form(&[("csrf", &csrf), ("post", "11")])),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(newest_restore_job(&pool).await.is_none());
}

#[sqlx::test]
async fn someone_elses_job_and_unfinished_or_dry_jobs_cannot_be_undone(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let bob = make_user(&pool, "bob", "bob-blog").await;
    let theirs = live_job_that_changed(&pool, alice, "done", &["11"]).await;
    let running = live_job_that_changed(&pool, bob, "running", &["22"]).await;
    let app = app(pool.clone(), None);
    let cookie = login_cookie(&app, bob).await;
    let csrf = csrf_for(&app, &cookie).await;

    let not_mine = send(
        &app,
        post_form(
            &format!("/jobs/{theirs}/undo"),
            &cookie,
            form(&[("csrf", &csrf), ("post", "11")]),
        ),
    )
    .await;
    let unfinished = send(
        &app,
        post_form(
            &format!("/jobs/{running}/undo"),
            &cookie,
            form(&[("csrf", &csrf), ("post", "22")]),
        ),
    )
    .await;

    assert_eq!(not_mine.status(), StatusCode::NOT_FOUND);
    assert_eq!(unfinished.status(), StatusCode::BAD_REQUEST);
    assert!(newest_restore_job(&pool).await.is_none());
}

#[sqlx::test]
async fn a_restore_job_page_says_restored_and_offers_no_undo(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let restore: Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (user_id, kind, params, status, progress)
         VALUES ($1, 'restore_posts', $2, 'done', '{\"changed\": 2}') RETURNING id",
    )
    .bind(alice)
    .bind(json!({"blog": "alice-blog", "undo_of": Uuid::new_v4()}))
    .fetch_one(&pool)
    .await
    .unwrap();
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let html =
        body_string(send(&app, get_req(&format!("/jobs/{restore}"), Some(&cookie))).await).await;
    let list = body_string(send(&app, get_req("/jobs", Some(&cookie))).await).await;

    assert!(html.contains("Posts made public again"), "{html}");
    assert!(
        html.contains("Make posts public again: alice-blog"),
        "{html}"
    );
    assert!(!html.contains("/undo"), "{html}");
    assert!(list.contains("Undo"), "{list}");
    assert!(list.contains("2 posts restored"), "{list}");
}

#[sqlx::test]
async fn live_runs_dry_runs_and_undos_get_different_pill_styles(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    finished_dry_run(&pool, alice, "done", &["11"]).await;
    live_job_that_changed(&pool, alice, "done", &["11"]).await;
    sqlx::query(
        "INSERT INTO jobs (user_id, kind, params, status) VALUES ($1, 'restore_posts', $2, 'done')",
    )
    .bind(alice)
    .bind(json!({"blog": "alice-blog", "undo_of": Uuid::new_v4()}))
    .execute(&pool)
    .await
    .unwrap();
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let html = body_string(send(&app, get_req("/jobs", Some(&cookie))).await).await;

    assert!(html.contains(r#"pill small outline">Dry run"#), "{html}");
    assert!(html.contains(r#"pill small live">Live run"#), "{html}");
    assert!(html.contains(r#"pill small undo">Undo"#), "{html}");
}

#[sqlx::test]
async fn an_undo_jobs_page_lists_the_posts_it_made_public_again(pool: PgPool) {
    let alice = make_user(&pool, "alice", "alice-blog").await;
    let live = live_job_that_changed(&pool, alice, "done", &["11", "22", "33"]).await;
    let restore: Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (user_id, kind, params, status, progress)
         VALUES ($1, 'restore_posts', $2, 'done', '{\"changed\": 2}') RETURNING id",
    )
    .bind(alice)
    .bind(json!({"blog": "alice-blog", "undo_of": live}))
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE job_changed_items SET restored_at = now(), restored_by = $1 WHERE post_id IN ('11', '33')",
    )
    .bind(restore)
    .execute(&pool)
    .await
    .unwrap();
    let app = app(pool, None);
    let cookie = login_cookie(&app, alice).await;

    let html =
        body_string(send(&app, get_req(&format!("/jobs/{restore}"), Some(&cookie))).await).await;

    assert!(
        html.contains("https://alice-blog.tumblr.com/post/11"),
        "{html}"
    );
    assert!(
        html.contains("https://alice-blog.tumblr.com/post/33"),
        "{html}"
    );
    assert!(
        !html.contains("/post/22"),
        "only the posts this undo restored: {html}"
    );
    assert!(
        !html.contains(r#"name="post""#),
        "no checkboxes on an undo: {html}"
    );
}
