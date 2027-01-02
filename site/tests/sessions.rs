mod common;

use common::{body_string, cookie_pair, get_req, post_form, send, set_cookie};

use axum::Router;
use axum::extract::Path;
use axum::http::{StatusCode, header};
use axum::routing::get;
use sqlx::PgPool;
use tower_sessions::Session;
use tumblr_site::auth::session;
use tumblr_site::db::users;
use tumblr_site::web;
use uuid::Uuid;

// Test-only routes so we can start a session without the Tumblr login flow (that arrives in
// a later task). They are merged into the real routes, then wrapped in the real layers.
async fn touch(session: Session) -> &'static str {
    session.insert("touched", true).await.unwrap();
    "ok"
}

async fn test_login(session: Session, Path(id): Path<Uuid>) -> &'static str {
    session::login(&session, id).await.unwrap();
    "ok"
}

fn app(pool: PgPool) -> Router {
    let extra = Router::new()
        .route("/test/touch", get(touch))
        .route("/test/login/{id}", get(test_login));
    web::build(
        web::routes().merge(extra),
        common::test_state_with_pool(pool),
    )
}

async fn make_user(pool: &PgPool) -> Uuid {
    users::upsert_with_blogs(pool, "alice", &[])
        .await
        .unwrap()
        .id
}

/// Log in through the test route and return the session cookie.
async fn login_cookie(app: &Router, user_id: Uuid) -> String {
    cookie_pair(&send(app, get_req(&format!("/test/login/{user_id}"), None)).await)
}

#[sqlx::test]
async fn dashboard_redirects_anonymous_to_home(pool: PgPool) {
    let response = send(&app(pool), get_req("/dashboard", None)).await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/");
}

#[sqlx::test]
async fn session_cookie_is_host_prefixed_secure_httponly_lax(pool: PgPool) {
    let user_id = make_user(&pool).await;

    let response = send(&app(pool), get_req(&format!("/test/login/{user_id}"), None)).await;

    let cookie = set_cookie(&response);
    assert!(cookie.starts_with("__Host-session="), "{cookie}");
    assert!(cookie.contains("Secure"), "{cookie}");
    assert!(cookie.contains("HttpOnly"), "{cookie}");
    assert!(cookie.contains("SameSite=Lax"), "{cookie}");
    assert!(cookie.contains("Path=/"), "{cookie}");
    assert!(!cookie.contains("Domain"), "{cookie}");
}

#[sqlx::test]
async fn login_cycles_session_id(pool: PgPool) {
    let user_id = make_user(&pool).await;
    let app = app(pool);

    // An anonymous visitor gets a session (here, because something was stored in it)...
    let before = cookie_pair(&send(&app, get_req("/test/touch", None)).await);
    // ...and logging in must hand them a different session ID (prevents session fixation).
    let login = send(
        &app,
        get_req(&format!("/test/login/{user_id}"), Some(&before)),
    )
    .await;
    let after = cookie_pair(&login);

    assert_ne!(before, after);
}

#[sqlx::test]
async fn logout_without_csrf_is_403(pool: PgPool) {
    let user_id = make_user(&pool).await;
    let app = app(pool);
    let cookie = login_cookie(&app, user_id).await;

    let response = send(
        &app,
        post_form("/auth/logout", &cookie, "csrf=wrong".into()),
    )
    .await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    // And we are still logged in.
    assert_eq!(
        send(&app, get_req("/dashboard", Some(&cookie)))
            .await
            .status(),
        StatusCode::OK
    );
}

#[sqlx::test]
async fn logout_with_csrf_clears_session(pool: PgPool) {
    let user_id = make_user(&pool).await;
    let app = app(pool);
    let cookie = login_cookie(&app, user_id).await;

    // The dashboard shows who we are and carries the CSRF token in its logout form.
    let dashboard = send(&app, get_req("/dashboard", Some(&cookie))).await;
    assert_eq!(dashboard.status(), StatusCode::OK);
    let html = body_string(dashboard).await;
    assert!(html.contains("alice"), "{html}");
    let marker = r#"name="csrf" value=""#;
    let start = html.find(marker).expect("csrf field in dashboard") + marker.len();
    let token = &html[start..start + html[start..].find('"').unwrap()];

    let logout = send(
        &app,
        post_form("/auth/logout", &cookie, format!("csrf={token}")),
    )
    .await;
    assert_eq!(logout.status(), StatusCode::SEE_OTHER);
    assert_eq!(logout.headers()[header::LOCATION], "/");

    // The old cookie no longer works.
    let after = send(&app, get_req("/dashboard", Some(&cookie))).await;
    assert_eq!(after.status(), StatusCode::SEE_OTHER);
}

#[sqlx::test]
async fn session_of_a_deleted_user_is_treated_as_anonymous(pool: PgPool) {
    let user_id = make_user(&pool).await;
    let app = app(pool.clone());
    let cookie = login_cookie(&app, user_id).await;
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user_id)
        .execute(&pool)
        .await
        .unwrap();

    let response = send(&app, get_req("/dashboard", Some(&cookie))).await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}
