mod common;

use std::sync::Arc;

use common::*;
use secrecy::{ExposeSecret, SecretString};
use serde_json::json;
use sqlx::PgPool;
use tumblr_site::db::{connections, users};
use tumblr_site::tumblr::client::{HttpTumblr, TumblrApi};
use tumblr_site::tumblr::error::TumblrError;
use tumblr_site::tumblr::types::{PostState, PostsQuery, TokenSet, UserId};
use wiremock::matchers::{body_string_contains, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Creates user "alice" with stored tokens that expire in `expires_in_secs`, and a client
/// pointed at the mock Tumblr.
async fn setup(pool: PgPool, tumblr: &MockServer, expires_in_secs: i64) -> (HttpTumblr, UserId) {
    let user = users::upsert_with_blogs(&pool, "alice", &[])
        .await
        .unwrap()
        .id;
    let tokens = TokenSet {
        access_token: SecretString::from("old-access".to_string()),
        refresh_token: Some(SecretString::from("old-refresh".to_string())),
        expires_in_secs,
    };
    connections::save(&pool, &TEST_TOKEN_KEY, user, &tokens)
        .await
        .unwrap();
    let config = test_config_with(&[("TUMBLR_API_BASE", &tumblr.uri())]);
    (
        HttpTumblr::new(reqwest::Client::new(), Arc::new(config), pool),
        user,
    )
}

fn user_info_body() -> serde_json::Value {
    json!({"meta": {"status": 200, "msg": "OK"},
           "response": {"user": {"name": "alice", "blogs": []}}})
}

fn token_response(access: &str, refresh: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "access_token": access, "refresh_token": refresh, "expires_in": 2520, "token_type": "bearer"
    }))
}

async fn mount_user_info_for(tumblr: &MockServer, bearer: &str, response: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path("/v2/user/info"))
        .and(header("authorization", format!("Bearer {bearer}").as_str()))
        .respond_with(response)
        .mount(tumblr)
        .await;
}

async fn mount_token_endpoint(tumblr: &MockServer, response: ResponseTemplate, calls: u64) {
    Mock::given(method("POST"))
        .and(path("/v2/oauth2/token"))
        .respond_with(response)
        .expect(calls)
        .mount(tumblr)
        .await;
}

fn posts_body(posts: serde_json::Value, next: Option<&str>) -> serde_json::Value {
    let links = match next {
        Some(n) => json!({"next": {"query_params": {"page_number": n}}}),
        None => json!({}),
    };
    json!({"meta": {"status": 200, "msg": "OK"}, "response": {"posts": posts, "_links": links}})
}

fn post_json(id: &str, state: &str) -> serde_json::Value {
    json!({"id_string": id, "post_url": format!("https://alice.tumblr.com/post/{id}"),
           "reblog_key": "rk", "state": state, "is_pinned": false, "date": "2020-01-01 12:00:00 GMT"})
}

#[sqlx::test]
async fn posts_decodes_a_page_and_next_page_number(pool: PgPool) {
    let tumblr = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/blog/alice.tumblr.com/posts"))
        .and(query_param("limit", "50"))
        .and(query_param("tag", "cats"))
        .and(query_param("before", "1700000000"))
        .and(query_param("page_number", "abc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(posts_body(
            json!([post_json("1", "published"), post_json("2", "private")]),
            Some("def"),
        )))
        .mount(&tumblr)
        .await;
    let (client, user) = setup(pool, &tumblr, 3600).await;
    let query = PostsQuery {
        before: Some(1_700_000_000),
        page_number: Some("abc".into()),
        tag: Some("cats".into()),
        limit: 50,
    };

    let page = client.posts(user, "alice", &query).await.unwrap();

    assert_eq!(page.next_page_number.as_deref(), Some("def"));
    assert_eq!(page.posts.len(), 2);
    assert_eq!(page.posts[0].id, "1");
    assert_eq!(page.posts[0].state, PostState::Published);
    assert_eq!(page.posts[1].state, PostState::Private);
    assert!(!page.posts[0].is_pinned);
}

#[sqlx::test]
async fn unknown_post_state_decodes_as_other(pool: PgPool) {
    let tumblr = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/blog/alice.tumblr.com/posts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(posts_body(
            json!([
                post_json("1", "draft"),
                post_json("2", "queue"),
                post_json("3", "something-new")
            ]),
            None,
        )))
        .mount(&tumblr)
        .await;
    let (client, user) = setup(pool, &tumblr, 3600).await;

    let page = client
        .posts(user, "alice", &PostsQuery::default())
        .await
        .unwrap();

    assert!(page.posts.iter().all(|p| p.state == PostState::Other));
    assert_eq!(page.next_page_number, None);
}

#[sqlx::test]
async fn status_429_is_rate_limited(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_user_info_for(
        &tumblr,
        "old-access",
        ResponseTemplate::new(429)
            .set_body_json(json!({"meta": {"status": 429, "msg": "Limit Exceeded"}})),
    )
    .await;
    let (client, user) = setup(pool, &tumblr, 3600).await;

    assert!(matches!(
        client.user_info(user).await,
        Err(TumblrError::RateLimited)
    ));
}

#[sqlx::test]
async fn status_401_refreshes_once_and_retries_then_succeeds(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_user_info_for(&tumblr, "old-access", ResponseTemplate::new(401)).await;
    mount_user_info_for(
        &tumblr,
        "new-access",
        ResponseTemplate::new(200).set_body_json(user_info_body()),
    )
    .await;
    mount_token_endpoint(&tumblr, token_response("new-access", "new-refresh"), 1).await;
    let (client, user) = setup(pool.clone(), &tumblr, 3600).await;

    let info = client.user_info(user).await.unwrap();

    assert_eq!(info.name, "alice");
    let stored = connections::load(&pool, &TEST_TOKEN_KEY, user)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.access_token.expose_secret(), "new-access");
    assert_eq!(stored.refresh_token.expose_secret(), "new-refresh");
}

#[sqlx::test]
async fn status_401_after_refresh_marks_needs_reauth(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_user_info_for(&tumblr, "old-access", ResponseTemplate::new(401)).await;
    mount_user_info_for(&tumblr, "new-access", ResponseTemplate::new(401)).await;
    mount_token_endpoint(&tumblr, token_response("new-access", "new-refresh"), 1).await;
    let (client, user) = setup(pool.clone(), &tumblr, 3600).await;

    let result = client.user_info(user).await;

    assert!(matches!(result, Err(TumblrError::Unauthorized)));
    assert!(
        connections::load(&pool, &TEST_TOKEN_KEY, user)
            .await
            .unwrap()
            .unwrap()
            .needs_reauth
    );
}

#[sqlx::test]
async fn refresh_rejected_by_tumblr_marks_needs_reauth(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_user_info_for(&tumblr, "old-access", ResponseTemplate::new(401)).await;
    mount_token_endpoint(
        &tumblr,
        ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})),
        1,
    )
    .await;
    let (client, user) = setup(pool.clone(), &tumblr, 3600).await;

    let result = client.user_info(user).await;

    assert!(matches!(result, Err(TumblrError::Unauthorized)));
    assert!(
        connections::load(&pool, &TEST_TOKEN_KEY, user)
            .await
            .unwrap()
            .unwrap()
            .needs_reauth
    );
}

#[sqlx::test]
async fn refresh_server_error_does_not_mark_needs_reauth(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_user_info_for(&tumblr, "old-access", ResponseTemplate::new(401)).await;
    mount_token_endpoint(
        &tumblr,
        ResponseTemplate::new(503).set_body_string("try later"),
        1,
    )
    .await;
    let (client, user) = setup(pool.clone(), &tumblr, 3600).await;

    let result = client.user_info(user).await;

    assert!(matches!(result, Err(TumblrError::Api { status: 503, .. })));
    assert!(
        !connections::load(&pool, &TEST_TOKEN_KEY, user)
            .await
            .unwrap()
            .unwrap()
            .needs_reauth
    );
}

#[sqlx::test]
async fn html_502_body_is_an_error_not_a_panic(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_user_info_for(
        &tumblr,
        "old-access",
        ResponseTemplate::new(502).set_body_string("<html><body>Bad Gateway</body></html>"),
    )
    .await;
    let (client, user) = setup(pool, &tumblr, 3600).await;

    let result = client.user_info(user).await;

    match result {
        Err(TumblrError::Api {
            status: 502,
            message,
        }) => assert!(message.contains("Bad Gateway")),
        other => panic!("expected Api 502, got {other:?}"),
    }
}

#[sqlx::test]
async fn ok_response_with_unexpected_shape_is_a_decode_error(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_user_info_for(
        &tumblr,
        "old-access",
        ResponseTemplate::new(200).set_body_string("<html>not json</html>"),
    )
    .await;
    let (client, user) = setup(pool, &tumblr, 3600).await;

    assert!(matches!(
        client.user_info(user).await,
        Err(TumblrError::Decode(_))
    ));
}

#[sqlx::test]
async fn token_near_expiry_is_refreshed_before_the_call(pool: PgPool) {
    let tumblr = MockServer::start().await;
    // Expires in 60 seconds: inside the 5-minute refresh window.
    mount_user_info_for(
        &tumblr,
        "new-access",
        ResponseTemplate::new(200).set_body_json(user_info_body()),
    )
    .await;
    mount_token_endpoint(&tumblr, token_response("new-access", "new-refresh"), 1).await;
    let (client, user) = setup(pool, &tumblr, 60).await;

    assert_eq!(client.user_info(user).await.unwrap().name, "alice");
}

#[sqlx::test]
async fn token_far_from_expiry_is_not_refreshed(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_user_info_for(
        &tumblr,
        "old-access",
        ResponseTemplate::new(200).set_body_json(user_info_body()),
    )
    .await;
    mount_token_endpoint(&tumblr, token_response("new-access", "new-refresh"), 0).await;
    let (client, user) = setup(pool, &tumblr, 3600).await;

    assert_eq!(client.user_info(user).await.unwrap().name, "alice");
}

#[sqlx::test]
async fn concurrent_calls_refresh_only_once(pool: PgPool) {
    let tumblr = MockServer::start().await;
    mount_user_info_for(
        &tumblr,
        "new-access",
        ResponseTemplate::new(200).set_body_json(user_info_body()),
    )
    .await;
    // A slow token endpoint makes sure both callers really overlap.
    mount_token_endpoint(
        &tumblr,
        token_response("new-access", "new-refresh")
            .set_delay(std::time::Duration::from_millis(300)),
        1, // exactly one refresh, even with two callers
    )
    .await;
    let (client, user) = setup(pool, &tumblr, 60).await;

    let (a, b) = tokio::join!(client.user_info(user), client.user_info(user));

    assert_eq!(a.unwrap().name, "alice");
    assert_eq!(b.unwrap().name, "alice");
}

#[sqlx::test]
async fn user_without_a_connection_is_unauthorized(pool: PgPool) {
    let tumblr = MockServer::start().await;
    let user = users::upsert_with_blogs(&pool, "alice", &[])
        .await
        .unwrap()
        .id;
    let config = test_config_with(&[("TUMBLR_API_BASE", &tumblr.uri())]);
    let client = HttpTumblr::new(reqwest::Client::new(), Arc::new(config), pool);

    assert!(matches!(
        client.user_info(user).await,
        Err(TumblrError::Unauthorized)
    ));
}

#[sqlx::test]
async fn connection_needing_reauth_is_unauthorized_without_calling_tumblr(pool: PgPool) {
    let tumblr = MockServer::start().await; // no mocks mounted: any request would 404
    let (client, user) = setup(pool.clone(), &tumblr, 3600).await;
    connections::mark_needs_reauth(&pool, user).await.unwrap();

    assert!(matches!(
        client.user_info(user).await,
        Err(TumblrError::Unauthorized)
    ));
    assert!(tumblr.received_requests().await.unwrap().is_empty());
}

#[sqlx::test]
async fn make_private_posts_state_private_form(pool: PgPool) {
    let tumblr = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v2/blog/alice.tumblr.com/post/edit"))
        .and(header("authorization", "Bearer old-access"))
        .and(body_string_contains("id=123"))
        .and(body_string_contains("state=private"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"meta": {"status": 200}, "response": {"id": "123"}})),
        )
        .expect(1)
        .mount(&tumblr)
        .await;
    let (client, user) = setup(pool, &tumblr, 3600).await;

    client.make_private(user, "alice", "123").await.unwrap();
}

#[sqlx::test]
async fn make_published_posts_state_published_form(pool: PgPool) {
    let tumblr = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v2/blog/alice.tumblr.com/post/edit"))
        .and(header("authorization", "Bearer old-access"))
        .and(body_string_contains("id=123"))
        .and(body_string_contains("state=published"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"meta": {"status": 200}, "response": {"id": "123"}})),
        )
        .expect(1)
        .mount(&tumblr)
        .await;
    let (client, user) = setup(pool, &tumblr, 3600).await;

    client.make_published(user, "alice", "123").await.unwrap();
}

#[sqlx::test]
async fn total_posts_reads_the_blogs_post_count(pool: PgPool) {
    let tumblr = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/blog/b.tumblr.com/posts"))
        .and(query_param("limit", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"response": {"posts": [], "total_posts": 1234}})),
        )
        .mount(&tumblr)
        .await;
    let (client, user) = setup(pool, &tumblr, 3600).await;

    assert_eq!(client.total_posts(user, "b").await.unwrap(), 1234);
}

#[sqlx::test]
async fn total_posts_with_no_count_in_the_answer_is_a_decode_error_not_a_panic(pool: PgPool) {
    let tumblr = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/blog/b.tumblr.com/posts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response": {"posts": []}})))
        .mount(&tumblr)
        .await;
    let (client, user) = setup(pool, &tumblr, 3600).await;

    assert!(matches!(
        client.total_posts(user, "b").await,
        Err(TumblrError::Decode(_))
    ));
}

#[tokio::test]
async fn a_tumblr_that_never_answers_becomes_a_network_error_instead_of_hanging_forever() {
    use std::time::Duration;
    let tumblr = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(3))
                .set_body_json(user_info_body()),
        )
        .mount(&tumblr)
        .await;
    let config = test_config_with(&[("TUMBLR_API_BASE", &tumblr.uri())]);
    let http = tumblr_site::tumblr::client::http_client(Duration::from_millis(300));

    let result = tumblr_site::tumblr::client::fetch_user_info(
        &http,
        &config,
        &SecretString::from("t".to_string()),
    )
    .await;

    assert!(matches!(result, Err(TumblrError::Network(_))), "{result:?}");
}
