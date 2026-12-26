mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;
use tumblr_site::web::router;

#[tokio::test]
async fn home_page_has_login_link() {
    let app = router(common::test_state());

    let response = app
        .oneshot(Request::get("/").body(Body::empty()).unwrap())
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let html = String::from_utf8(body.to_vec()).unwrap();
    assert!(
        html.contains(r#"href="/auth/login""#),
        "missing login href in: {html}"
    );
    assert!(html.contains("Log in with Tumblr"));
}

#[tokio::test]
async fn htmx_is_served_as_javascript() {
    let app = router(common::test_state());

    let response = app
        .oneshot(
            Request::get("/static/htmx.min.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/javascript");
}
