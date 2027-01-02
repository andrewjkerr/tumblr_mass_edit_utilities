mod common;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::*;
use sqlx::PgPool;
use tumblr_site::web;

fn app(pool: PgPool, trust_forwarded_for: bool) -> Router {
    let value = if trust_forwarded_for { "true" } else { "false" };
    web::router(test_state_with(
        pool,
        test_config_with(&[("TRUST_FORWARDED_FOR", value)]),
    ))
}

fn from_ip(uri: &str, forwarded_for: &str) -> Request<Body> {
    Request::get(uri)
        .header("x-forwarded-for", forwarded_for)
        .body(Body::empty())
        .unwrap()
}

#[sqlx::test]
async fn oversized_body_is_413(pool: PgPool) {
    let big = "a".repeat(70 * 1024);

    let response = send(
        &app(pool, false),
        post_form("/auth/logout", "", format!("csrf={big}")),
    )
    .await;

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[sqlx::test]
async fn a_normal_sized_body_is_not_rejected_for_size(pool: PgPool) {
    let response = send(
        &app(pool, false),
        post_form("/auth/logout", "", "csrf=abc".to_string()),
    )
    .await;

    // No session, so the CSRF check says 403; the point is that it is not 413.
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[sqlx::test]
async fn eleventh_login_request_in_a_minute_is_429(pool: PgPool) {
    let app = app(pool, false);

    for attempt in 1..=10 {
        let response = send(&app, get_req("/auth/login", None)).await;
        assert_eq!(
            response.status(),
            StatusCode::SEE_OTHER,
            "request {attempt}"
        );
    }
    let eleventh = send(&app, get_req("/auth/login", None)).await;

    assert_eq!(eleventh.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(eleventh.headers().contains_key(header::RETRY_AFTER));
}

#[sqlx::test]
async fn login_and_callback_share_one_limit_per_address(pool: PgPool) {
    let app = app(pool, false);
    for _ in 0..5 {
        send(&app, get_req("/auth/login", None)).await;
        send(&app, get_req("/auth/callback", None)).await;
    }

    let next = send(&app, get_req("/auth/callback", None)).await;

    assert_eq!(next.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[sqlx::test]
async fn other_pages_are_not_rate_limited(pool: PgPool) {
    let app = app(pool, false);
    for _ in 0..30 {
        assert_eq!(
            send(&app, get_req("/", None)).await.status(),
            StatusCode::OK
        );
    }
}

#[sqlx::test]
async fn each_address_has_its_own_limit_when_the_proxy_is_trusted(pool: PgPool) {
    let app = app(pool, true);
    for _ in 0..10 {
        send(&app, from_ip("/auth/login", "1.1.1.1")).await;
    }

    let same = send(&app, from_ip("/auth/login", "1.1.1.1")).await;
    let other = send(&app, from_ip("/auth/login", "2.2.2.2")).await;

    assert_eq!(same.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(other.status(), StatusCode::SEE_OTHER);
}

#[sqlx::test]
async fn only_the_last_forwarded_address_counts_because_earlier_ones_can_be_faked(pool: PgPool) {
    let app = app(pool, true);
    for attempt in 0..10 {
        // The client invents a different first address each time; the proxy appends the real one.
        send(
            &app,
            from_ip("/auth/login", &format!("9.9.9.{attempt}, 3.3.3.3")),
        )
        .await;
    }

    let response = send(&app, from_ip("/auth/login", "8.8.8.8, 3.3.3.3")).await;

    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[sqlx::test]
async fn forwarded_for_is_ignored_when_the_proxy_is_not_trusted(pool: PgPool) {
    let app = app(pool, false);
    for attempt in 0..10 {
        send(&app, from_ip("/auth/login", &format!("4.4.4.{attempt}"))).await;
    }

    // A different claimed address does not buy a fresh allowance.
    let response = send(&app, from_ip("/auth/login", "5.5.5.5")).await;

    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
}
