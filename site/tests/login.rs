mod common;

use axum::Router;
use axum::http::{StatusCode, header};
use common::*;
use secrecy::ExposeSecret;
use serde_json::json;
use sqlx::PgPool;
use tumblr_site::auth::allowlist::is_allowed;
use tumblr_site::db::{connections, users};
use tumblr_site::tumblr::oauth;
use tumblr_site::tumblr::types::BlogInfo;
use tumblr_site::web;
use url::Url;
use wiremock::matchers::{body_string_contains, header as header_is, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A router whose "Tumblr" is the given mock server.
fn app(pool: PgPool, tumblr: &MockServer) -> Router {
    let config = test_config_with(&[("TUMBLR_API_BASE", &tumblr.uri())]);
    web::router(test_state_with(pool, config))
}

fn token_response() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "access_token": "access-1",
        "token_type": "bearer",
        "expires_in": 2520,
        "scope": "basic write offline_access",
        "refresh_token": "refresh-1"
    }))
}

fn user_info_response(name: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "meta": {"status": 200, "msg": "OK"},
        "response": {"user": {"name": name, "blogs": [
            {"name": name, "url": format!("https://{name}.tumblr.com/"), "primary": true},
            {"name": "sideblog", "url": "https://sideblog.tumblr.com/", "primary": false}
        ]}}
    }))
}

async fn mount_token_endpoint(
    server: &MockServer,
    response: ResponseTemplate,
    expected_calls: u64,
) {
    Mock::given(method("POST"))
        .and(path("/v2/oauth2/token"))
        .respond_with(response)
        .expect(expected_calls)
        .mount(server)
        .await;
}

async fn mount_user_info(server: &MockServer, name: &str) {
    Mock::given(method("GET"))
        .and(path("/v2/user/info"))
        .and(header_is("authorization", "Bearer access-1"))
        .respond_with(user_info_response(name))
        .mount(server)
        .await;
}

/// Visit /auth/login like a browser: returns (session cookie, the `state` Tumblr will echo back).
async fn start_login(app: &Router) -> (String, String) {
    let response = send(app, get_req("/auth/login", None)).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let cookie = cookie_pair(&response);
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    let state = Url::parse(location)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .expect("state in authorize URL")
        .1
        .to_string();
    (cookie, state)
}

async fn user_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn login_redirects_to_tumblr_with_state_and_scopes(pool: PgPool) {
    let tumblr = MockServer::start().await;

    let response = send(&app(pool, &tumblr), get_req("/auth/login", None)).await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = Url::parse(response.headers()[header::LOCATION].to_str().unwrap()).unwrap();
    assert_eq!(location.host_str(), Some("www.tumblr.com"));
    assert_eq!(location.path(), "/oauth2/authorize");
    let q: std::collections::HashMap<_, _> = location.query_pairs().into_owned().collect();
    assert_eq!(q["client_id"], "id");
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["scope"], "basic write offline_access");
    assert_eq!(q["redirect_uri"], "https://example.ts.net/auth/callback");
    assert!(q["state"].len() >= 32);
    assert_eq!(q["code_challenge_method"], "S256");
    assert!(!q["code_challenge"].is_empty());
    // The session cookie that remembers `state` is set on this response.
    assert!(set_cookie(&response).starts_with("__Host-session="));
}

#[sqlx::test]
async fn callback_with_wrong_state_is_400_and_creates_nothing(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_token_endpoint(&tumblr, token_response(), 0).await; // must NOT be called
    let app = app(pool.clone(), &tumblr);
    let (cookie, _real_state) = start_login(&app).await;

    let response = send(
        &app,
        get_req("/auth/callback?code=c&state=forged", Some(&cookie)),
    )
    .await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(user_count(&pool).await, 0);
}

#[sqlx::test]
async fn callback_without_a_login_session_is_400(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_token_endpoint(&tumblr, token_response(), 0).await;

    let response = send(
        &app(pool, &tumblr),
        get_req("/auth/callback?code=c&state=whatever", None),
    )
    .await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[sqlx::test]
async fn callback_with_allowed_user_creates_user_blogs_and_encrypted_connection_and_logs_in(
    pool: PgPool,
) {
    let tumblr = MockServer::start().await;
    mount_token_endpoint(&tumblr, token_response(), 1).await;
    mount_user_info(&tumblr, "alice").await;
    let app = app(pool.clone(), &tumblr);
    let (cookie, state) = start_login(&app).await;

    let response = send(
        &app,
        get_req(
            &format!("/auth/callback?code=thecode&state={state}"),
            Some(&cookie),
        ),
    )
    .await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/dashboard");
    // Logging in replaced the session ID, so the browser must use the new cookie.
    let new_cookie = cookie_pair(&response);
    assert_ne!(new_cookie, cookie);

    let user_id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM users WHERE tumblr_name = 'alice'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let blogs = users::blogs_for(&pool, user_id).await.unwrap();
    let names: Vec<_> = blogs
        .iter()
        .map(|b| (b.name.as_str(), b.is_primary))
        .collect();
    assert_eq!(names, vec![("alice", true), ("sideblog", false)]);
    let stored = connections::load(&pool, &TEST_TOKEN_KEY, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.access_token.expose_secret(), "access-1");
    assert_eq!(stored.refresh_token.expose_secret(), "refresh-1");

    // And the new session really is logged in.
    let dashboard = send(&app, get_req("/dashboard", Some(&new_cookie))).await;
    assert_eq!(dashboard.status(), StatusCode::OK);
}

#[sqlx::test]
async fn a_successful_login_counts_its_two_tumblr_calls_in_the_site_total(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_token_endpoint(&tumblr, token_response(), 1).await;
    mount_user_info(&tumblr, "alice").await;
    let app = app(pool.clone(), &tumblr);
    let (cookie, state) = start_login(&app).await;

    send(
        &app,
        get_req(
            &format!("/auth/callback?code=c&state={state}"),
            Some(&cookie),
        ),
    )
    .await;

    // token exchange + user info, both before we knew who the user was
    let calls: i64 = sqlx::query_scalar("SELECT count(*) FROM api_calls WHERE user_id IS NULL")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(calls, 2);
}

#[sqlx::test]
async fn callback_with_user_not_on_allowlist_shows_not_invited_and_stores_nothing(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_token_endpoint(&tumblr, token_response(), 1).await;
    mount_user_info(&tumblr, "mallory").await;
    let app = app(pool.clone(), &tumblr);
    let (cookie, state) = start_login(&app).await;

    let response = send(
        &app,
        get_req(
            &format!("/auth/callback?code=c&state={state}"),
            Some(&cookie),
        ),
    )
    .await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(
        body_string(response)
            .await
            .to_lowercase()
            .contains("not invited")
    );
    assert_eq!(user_count(&pool).await, 0);
    let connections: i64 = sqlx::query_scalar("SELECT count(*) FROM tumblr_connections")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(connections, 0);
}

#[sqlx::test]
async fn callback_when_token_exchange_fails_shows_error_page(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_token_endpoint(
        &tumblr,
        ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})),
        1,
    )
    .await;
    let app = app(pool.clone(), &tumblr);
    let (cookie, state) = start_login(&app).await;

    let response = send(
        &app,
        get_req(
            &format!("/auth/callback?code=bad&state={state}"),
            Some(&cookie),
        ),
    )
    .await;

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(body_string(response).await.contains("Could not log in"));
    assert_eq!(user_count(&pool).await, 0);
}

#[sqlx::test]
async fn callback_with_error_param_shows_cancelled_page(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_token_endpoint(&tumblr, token_response(), 0).await;
    let app = app(pool, &tumblr);
    let (cookie, state) = start_login(&app).await;

    let response = send(
        &app,
        get_req(
            &format!("/auth/callback?error=access_denied&state={state}"),
            Some(&cookie),
        ),
    )
    .await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(body_string(response).await.contains("cancelled"));
}

#[sqlx::test]
async fn callback_state_can_only_be_used_once(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_token_endpoint(&tumblr, token_response(), 1).await;
    mount_user_info(&tumblr, "alice").await;
    let app = app(pool, &tumblr);
    let (cookie, state) = start_login(&app).await;
    let url = format!("/auth/callback?code=c&state={state}");

    assert_eq!(
        send(&app, get_req(&url, Some(&cookie))).await.status(),
        StatusCode::SEE_OTHER
    );
    // Replaying the same callback (with the old cookie) must fail.
    assert_eq!(
        send(&app, get_req(&url, Some(&cookie))).await.status(),
        StatusCode::BAD_REQUEST
    );
}

#[test]
fn allowlist_is_case_insensitive() {
    let config = test_config();
    assert!(is_allowed(&config, "alice"));
    assert!(is_allowed(&config, "ALICE"));
    assert!(!is_allowed(&config, "mallory"));
}

#[test]
fn authorize_url_omits_pkce_when_there_is_no_challenge() {
    let url = oauth::authorize_url(&test_config(), "s", None);
    assert!(!url.query().unwrap().contains("code_challenge"));
}

#[tokio::test]
async fn exchange_code_sends_form_with_grant_type_authorization_code() {
    let tumblr = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v2/oauth2/token"))
        .and(body_string_contains("grant_type=authorization_code"))
        .and(body_string_contains("code=thecode"))
        .and(body_string_contains("client_id=id"))
        .and(body_string_contains("client_secret=secret"))
        .and(body_string_contains(
            "redirect_uri=https%3A%2F%2Fexample.ts.net%2Fauth%2Fcallback",
        ))
        .and(body_string_contains("code_verifier=verifier"))
        .respond_with(token_response())
        .expect(1)
        .mount(&tumblr)
        .await;
    let config = test_config_with(&[("TUMBLR_API_BASE", &tumblr.uri())]);

    let tokens = oauth::exchange_code(
        &reqwest::Client::new(),
        &config,
        "thecode",
        Some("verifier"),
    )
    .await
    .unwrap();

    assert_eq!(tokens.access_token.expose_secret(), "access-1");
    assert_eq!(tokens.refresh_token.unwrap().expose_secret(), "refresh-1");
    assert_eq!(tokens.expires_in_secs, 2520);
}

#[tokio::test]
async fn refresh_sends_grant_type_refresh_token() {
    let tumblr = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v2/oauth2/token"))
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains("refresh_token=old-refresh"))
        .and(body_string_contains("client_id=id"))
        .respond_with(token_response())
        .expect(1)
        .mount(&tumblr)
        .await;
    let config = test_config_with(&[("TUMBLR_API_BASE", &tumblr.uri())]);

    let tokens = oauth::refresh(
        &reqwest::Client::new(),
        &config,
        &"old-refresh".to_string().into(),
    )
    .await
    .unwrap();

    assert_eq!(tokens.access_token.expose_secret(), "access-1");
}

#[tokio::test]
async fn user_info_is_decoded_into_name_and_blogs() {
    let tumblr = MockServer::start().await;
    mount_user_info(&tumblr, "alice").await;
    let config = test_config_with(&[("TUMBLR_API_BASE", &tumblr.uri())]);

    let info = tumblr_site::tumblr::client::fetch_user_info(
        &reqwest::Client::new(),
        &config,
        &"access-1".to_string().into(),
    )
    .await
    .unwrap();

    assert_eq!(info.name, "alice");
    assert_eq!(
        info.blogs[0],
        BlogInfo {
            name: "alice".into(),
            url: "https://alice.tumblr.com/".into(),
            primary: true
        }
    );
}
