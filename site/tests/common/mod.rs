// Each test file compiles this module separately and uses only some of the helpers.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, Response, header};
use http_body_util::BodyExt;
use tower::ServiceExt;
use tumblr_site::config::Config;
use tumblr_site::web::AppState;

/// The 32-byte encryption key that `test_config`'s TOKEN_KEY decodes to.
pub const TEST_TOKEN_KEY: [u8; 32] = [0; 32];

/// A Config with dummy values, built the same way production builds one.
pub fn test_config() -> Config {
    test_config_with(&[])
}

/// Like `test_config`, with some variables replaced or added (e.g. `TUMBLR_API_BASE`).
pub fn test_config_with(overrides: &[(&str, &str)]) -> Config {
    let mut env: HashMap<String, String> = [
        ("DATABASE_URL", "postgres://localhost/test"),
        ("BASE_URL", "https://example.ts.net"),
        ("BIND_ADDR", "127.0.0.1:3000"),
        ("TUMBLR_CLIENT_ID", "id"),
        ("TUMBLR_CLIENT_SECRET", "secret"),
        ("TOKEN_KEY", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="),
        ("SESSION_SECRET", "a-long-enough-session-secret-0123456789"),
        ("ALLOWED_TUMBLR_NAMES", "alice"),
        // Live edits are off by default in production; tests that start real jobs need them on.
        ("ALLOW_EDITS", "true"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    for (k, v) in overrides {
        env.insert(k.to_string(), v.to_string());
    }
    Config::from_map(&env).unwrap()
}

/// State for tests that never touch the database. The pool is "lazy": it does not connect
/// until a query actually runs, so these tests work without Postgres.
pub fn test_state() -> AppState {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://nobody@localhost/none")
        .unwrap();
    test_state_with_pool(pool)
}

/// State for tests that use a real database (e.g. from `#[sqlx::test]`).
pub fn test_state_with_pool(pool: sqlx::PgPool) -> AppState {
    test_state_with(pool, test_config())
}

pub fn test_state_with(pool: sqlx::PgPool, config: Config) -> AppState {
    AppState {
        config: Arc::new(config),
        pool,
        http: reqwest::Client::new(),
    }
}

// ---- tiny HTTP helpers for driving the router in tests ----

pub async fn send(app: &Router, request: Request<Body>) -> Response<Body> {
    app.clone().oneshot(request).await.unwrap()
}

pub fn get_req(path: &str, cookie: Option<&str>) -> Request<Body> {
    let mut builder = Request::get(path);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    builder.body(Body::empty()).unwrap()
}

pub fn post_form(path: &str, cookie: &str, body: String) -> Request<Body> {
    Request::post(path)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap()
}

/// The full `Set-Cookie` header value, e.g. `__Host-session=...; Secure; HttpOnly`.
pub fn set_cookie(response: &Response<Body>) -> String {
    response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .to_string()
}

/// Just the `name=value` part, which is what a browser sends back in `Cookie:`.
pub fn cookie_pair(response: &Response<Body>) -> String {
    set_cookie(response).split(';').next().unwrap().to_string()
}

pub async fn body_string(response: Response<Body>) -> String {
    String::from_utf8(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap()
}
