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

#[tokio::test]
async fn privacy_and_terms_pages_are_public() {
    let app = router(common::test_state());

    for (uri, expected) in [("/privacy", "What we store"), ("/terms", "provided as is")] {
        let response = app
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains(expected), "{uri}");
    }
}

#[tokio::test]
async fn privacy_page_states_the_retention_period_and_how_to_delete() {
    let app = router(common::test_state());

    let response = app
        .oneshot(Request::get("/privacy").body(Body::empty()).unwrap())
        .await
        .unwrap();

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let html = String::from_utf8(body.to_vec()).unwrap();
    assert!(html.contains("90 days"));
    assert!(html.contains("Delete my data"));
    assert!(html.contains("encrypted"));
    // A dry run keeps a short piece of each matching post's text so it can be shown for review.
    assert!(html.contains("short summary"), "{html}");
}

#[tokio::test]
async fn the_footer_links_to_both_legal_pages() {
    let app = router(common::test_state());

    let response = app
        .oneshot(Request::get("/").body(Body::empty()).unwrap())
        .await
        .unwrap();

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let html = String::from_utf8(body.to_vec()).unwrap();
    assert!(html.contains(r#"href="/privacy""#));
    assert!(html.contains(r#"href="/terms""#));
}
