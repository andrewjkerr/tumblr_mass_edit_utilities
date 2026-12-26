mod common;

use std::sync::{Arc, Mutex};

use common::*;
use serde_json::json;
use sqlx::PgPool;
use time::OffsetDateTime;
use tumblr_site::db::jobs::{self, Job, JobKind, JobStatus};
use tumblr_site::db::{changed_items, connections, users};
use tumblr_site::jobs::privatize::{PrivatizeParams, PrivatizeRunner};
use tumblr_site::jobs::queue::{self, EnqueueResult};
use tumblr_site::jobs::runner::{JobKindRunner, RunnerConfig, StepOutcome, step_once};
use tumblr_site::tumblr::client::{HttpTumblr, TumblrApi};
use tumblr_site::tumblr::error::TumblrError;
use tumblr_site::tumblr::types::{
    Post, PostState, PostsPage, PostsQuery, TokenSet, UserId, UserInfo,
};
use uuid::Uuid;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

// ---- a fake Tumblr that remembers what happened to each post ----

#[derive(Default)]
struct FakeState {
    /// Every post on the blog, any order.
    posts: Vec<Post>,
    page_size: usize,
    /// `make_private` fails for this post ID.
    fail_edit_of: Option<String>,
    /// `posts` fails with this (once).
    fail_posts_with: Option<TumblrError>,
    edit_calls: Vec<String>,
    posts_calls: usize,
    /// After this many successful edits, `make_private` answers "out of budget".
    budget_runs_out_after_edits: Option<usize>,
}

#[derive(Clone, Default)]
struct FakeTumblr(Arc<Mutex<FakeState>>);

fn unix(date: &str) -> i64 {
    let format =
        time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second] GMT");
    time::PrimitiveDateTime::parse(date, format)
        .unwrap()
        .assume_utc()
        .unix_timestamp()
}

impl FakeTumblr {
    fn with_posts(posts: Vec<Post>, page_size: usize) -> Self {
        FakeTumblr(Arc::new(Mutex::new(FakeState {
            posts,
            page_size,
            ..Default::default()
        })))
    }

    fn state_of(&self, id: &str) -> PostState {
        self.0
            .lock()
            .unwrap()
            .posts
            .iter()
            .find(|p| p.id == id)
            .unwrap()
            .state
    }

    fn edit_calls(&self) -> Vec<String> {
        self.0.lock().unwrap().edit_calls.clone()
    }

    fn fail_edit_of(&self, id: &str) {
        self.0.lock().unwrap().fail_edit_of = Some(id.to_string());
    }

    fn stop_failing(&self) {
        self.0.lock().unwrap().fail_edit_of = None;
    }

    fn posts_calls(&self) -> usize {
        self.0.lock().unwrap().posts_calls
    }

    fn budget_runs_out_after(&self, edits: Option<usize>) {
        self.0.lock().unwrap().budget_runs_out_after_edits = edits;
    }

    fn fail_posts_with(&self, error: TumblrError) {
        self.0.lock().unwrap().fail_posts_with = Some(error);
    }
}

impl TumblrApi for FakeTumblr {
    async fn user_info(&self, _user: UserId) -> Result<UserInfo, TumblrError> {
        unimplemented!()
    }

    /// Newest first; pinned posts appear on every page, like the real Tumblr.
    async fn posts(
        &self,
        _user: UserId,
        _blog: &str,
        query: &PostsQuery,
    ) -> Result<PostsPage, TumblrError> {
        let mut state = self.0.lock().unwrap();
        state.posts_calls += 1;
        if let Some(error) = state.fail_posts_with.take() {
            return Err(error);
        }
        let before = query.before.unwrap_or(i64::MAX);
        let mut regular: Vec<&Post> = state
            .posts
            .iter()
            .filter(|p| !p.is_pinned && unix(&p.date) < before)
            .collect();
        regular.sort_by_key(|p| std::cmp::Reverse(unix(&p.date)));
        let mut page: Vec<Post> = state
            .posts
            .iter()
            .filter(|p| p.is_pinned)
            .cloned()
            .collect();
        page.extend(regular.into_iter().take(state.page_size).cloned());
        Ok(PostsPage {
            posts: page,
            next_page_number: None,
        })
    }

    async fn make_private(
        &self,
        _user: UserId,
        _blog: &str,
        post_id: &str,
    ) -> Result<(), TumblrError> {
        let mut state = self.0.lock().unwrap();
        if state
            .budget_runs_out_after_edits
            .is_some_and(|n| state.edit_calls.len() >= n)
        {
            return Err(TumblrError::BudgetExhausted {
                retry_at: OffsetDateTime::now_utc() + time::Duration::minutes(30),
                reason: "Hourly".into(),
            });
        }
        if state.fail_edit_of.as_deref() == Some(post_id) {
            return Err(TumblrError::Api {
                status: 500,
                message: "boom".into(),
            });
        }
        state.edit_calls.push(post_id.to_string());
        state
            .posts
            .iter_mut()
            .find(|p| p.id == post_id)
            .unwrap()
            .state = PostState::Private;
        Ok(())
    }

    async fn total_posts(&self, _user: UserId, _blog: &str) -> Result<i64, TumblrError> {
        Ok(self.0.lock().unwrap().posts.len() as i64)
    }
}

fn post(id: &str, state: PostState, pinned: bool, date: &str) -> Post {
    Post {
        id: id.into(),
        post_url: format!("https://b.tumblr.com/post/{id}"),
        reblog_key: "rk".into(),
        state,
        is_pinned: pinned,
        date: date.into(),
    }
}

fn published(id: &str, date: &str) -> Post {
    post(id, PostState::Published, false, date)
}

async fn make_user(pool: &PgPool) -> UserId {
    users::upsert_with_blogs(pool, "alice", &[])
        .await
        .unwrap()
        .id
}

async fn start_job(pool: &PgPool, user: UserId, params: PrivatizeParams) -> Job {
    match queue::enqueue(
        pool,
        user,
        JobKind::PrivatizePosts,
        serde_json::to_value(params).unwrap(),
    )
    .await
    .unwrap()
    {
        EnqueueResult::Created(job) => job,
        EnqueueResult::AlreadyActive(_) => panic!("already active"),
    }
}

fn params(dry_run: bool) -> PrivatizeParams {
    PrivatizeParams {
        blog: "b".into(),
        tag: None,
        before: None,
        dry_run,
    }
}

/// Run one step of the job the way the worker would: from the job row as it is now.
async fn step(
    pool: &PgPool,
    runner: &PrivatizeRunner<FakeTumblr>,
    user: UserId,
    job: Uuid,
) -> StepOutcome {
    let current = jobs::find_for_user(pool, user, job).await.unwrap().unwrap();
    runner.run_step(&current).await.unwrap()
}

async fn logged_ids(pool: &PgPool, job: Uuid) -> Vec<String> {
    sqlx::query_scalar("SELECT post_id FROM job_changed_items WHERE job_id = $1 ORDER BY post_id")
        .bind(job)
        .fetch_all(pool)
        .await
        .unwrap()
}

// ---- one step ----

#[sqlx::test]
async fn step_privatizes_eligible_posts_and_logs_each_id(pool: PgPool) {
    let user = make_user(&pool).await;
    let api = FakeTumblr::with_posts(
        vec![
            published("1", "2020-01-03 12:00:00 GMT"),
            published("2", "2020-01-02 12:00:00 GMT"),
            post("pin", PostState::Published, true, "2021-01-01 12:00:00 GMT"),
        ],
        50,
    );
    let runner = PrivatizeRunner::new(api.clone(), pool.clone());
    let job = start_job(&pool, user, params(false)).await;

    let outcome = step(&pool, &runner, user, job.id).await;

    assert_eq!(api.state_of("1"), PostState::Private);
    assert_eq!(api.state_of("2"), PostState::Private);
    assert_eq!(
        api.state_of("pin"),
        PostState::Published,
        "pinned posts are left alone"
    );
    assert_eq!(logged_ids(&pool, job.id).await, vec!["1", "2"]);
    let previous: Vec<String> =
        sqlx::query_scalar("SELECT previous_state FROM job_changed_items WHERE job_id = $1")
            .bind(job.id)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(previous, vec!["published", "published"]);
    // The page was not the last one we can tell yet (no older post to move the cursor to).
    assert!(matches!(outcome, StepOutcome::Continue | StepOutcome::Done));
    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert!(after.cursor.is_some(), "the cursor was saved");
    assert_eq!(after.progress["changed"], 2);
    assert_eq!(after.progress["pages"], 1);
}

#[sqlx::test]
async fn step_skips_draft_queue_and_unknown_states_and_never_logs_them(pool: PgPool) {
    let user = make_user(&pool).await;
    let api = FakeTumblr::with_posts(
        vec![
            published("pub", "2020-01-05 12:00:00 GMT"),
            post("draft", PostState::Other, false, "2020-01-04 12:00:00 GMT"),
            post("queued", PostState::Other, false, "2020-01-03 12:00:00 GMT"),
            post(
                "private",
                PostState::Private,
                false,
                "2020-01-02 12:00:00 GMT",
            ),
            published("ancient", "2006-05-05 12:00:00 GMT"),
        ],
        50,
    );
    let runner = PrivatizeRunner::new(api.clone(), pool.clone());
    let job = start_job(&pool, user, params(false)).await;

    step(&pool, &runner, user, job.id).await;

    assert_eq!(api.edit_calls(), vec!["pub"]);
    assert_eq!(logged_ids(&pool, job.id).await, vec!["pub"]);
    assert_eq!(api.state_of("draft"), PostState::Other);
}

#[sqlx::test]
async fn a_failure_mid_page_logs_what_changed_but_does_not_advance_the_cursor(pool: PgPool) {
    let user = make_user(&pool).await;
    let api = FakeTumblr::with_posts(
        vec![
            published("1", "2020-01-04 12:00:00 GMT"),
            published("2", "2020-01-03 12:00:00 GMT"),
            published("3", "2020-01-02 12:00:00 GMT"),
        ],
        50,
    );
    api.fail_edit_of("2");
    let runner = PrivatizeRunner::new(api.clone(), pool.clone());
    let job = start_job(&pool, user, params(false)).await;

    let outcome = step(&pool, &runner, user, job.id).await;

    // Post 1 really was changed on Tumblr, so it must be in the log...
    assert_eq!(api.state_of("1"), PostState::Private);
    assert_eq!(logged_ids(&pool, job.id).await, vec!["1"]);
    // ...but the page was not finished, so the cursor stays where it was.
    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.cursor, None);
    assert!(matches!(outcome, StepOutcome::Retry(_)));

    // Re-running the step is safe: post 1 is already private, so only 2 and 3 are changed.
    api.stop_failing();
    step(&pool, &runner, user, job.id).await;
    assert_eq!(logged_ids(&pool, job.id).await, vec!["1", "2", "3"]);
    assert_eq!(
        api.edit_calls(),
        vec!["1", "2", "3"],
        "no post was edited twice"
    );
}

#[sqlx::test]
async fn log_and_cursor_are_committed_together(pool: PgPool) {
    let user = make_user(&pool).await;
    let api = FakeTumblr::with_posts(
        vec![
            published("1", "2020-01-03 12:00:00 GMT"),
            published("2", "2020-01-02 12:00:00 GMT"),
        ],
        50,
    );
    let runner = PrivatizeRunner::new(api, pool.clone());
    let job = start_job(&pool, user, params(false)).await;

    step(&pool, &runner, user, job.id).await;

    // After a successful step both are visible, and they agree.
    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert!(after.cursor.is_some());
    assert_eq!(
        changed_items::count(&pool, job.id).await.unwrap(),
        after.progress["changed"]
    );
}

#[sqlx::test]
async fn dry_run_calls_no_edit_endpoint_and_logs_nothing(pool: PgPool) {
    let user = make_user(&pool).await;
    let api = FakeTumblr::with_posts(
        vec![
            published("1", "2020-01-03 12:00:00 GMT"),
            published("2", "2020-01-02 12:00:00 GMT"),
        ],
        50,
    );
    let runner = PrivatizeRunner::new(api.clone(), pool.clone());
    let job = start_job(&pool, user, params(true)).await;

    step(&pool, &runner, user, job.id).await;

    assert!(api.edit_calls().is_empty());
    assert_eq!(changed_items::count(&pool, job.id).await.unwrap(), 0);
    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.progress["would_change"], 2);
    assert_eq!(after.progress["changed"], 0);
    assert_eq!(api.state_of("1"), PostState::Published);
}

#[sqlx::test]
async fn empty_blog_finishes_done_with_zero_changed(pool: PgPool) {
    let user = make_user(&pool).await;
    let runner = PrivatizeRunner::new(FakeTumblr::with_posts(vec![], 50), pool.clone());
    let job = start_job(&pool, user, params(false)).await;

    let outcome = step(&pool, &runner, user, job.id).await;

    assert_eq!(outcome, StepOutcome::Done);
    assert_eq!(changed_items::count(&pool, job.id).await.unwrap(), 0);
}

#[sqlx::test]
async fn unauthorized_sets_job_needs_reauth(pool: PgPool) {
    let user = make_user(&pool).await;
    let api = FakeTumblr::with_posts(vec![published("1", "2020-01-03 12:00:00 GMT")], 50);
    api.fail_posts_with(TumblrError::Unauthorized);
    let runner = PrivatizeRunner::new(api, pool.clone());
    let job = start_job(&pool, user, params(false)).await;

    step_once(&pool, &runner, &RunnerConfig::default())
        .await
        .unwrap();

    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.status, JobStatus::NeedsReauth);
}

#[sqlx::test]
async fn rate_limited_requeues_with_run_after(pool: PgPool) {
    let user = make_user(&pool).await;
    let api = FakeTumblr::with_posts(vec![published("1", "2020-01-03 12:00:00 GMT")], 50);
    api.fail_posts_with(TumblrError::RateLimited);
    let runner = PrivatizeRunner::new(api, pool.clone());
    let job = start_job(&pool, user, params(false)).await;

    step_once(&pool, &runner, &RunnerConfig::default())
        .await
        .unwrap();

    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.status, JobStatus::Queued);
    assert!(after.run_after > OffsetDateTime::now_utc() + time::Duration::minutes(50));
    assert_eq!(after.attempts, 0);
}

#[sqlx::test]
async fn a_walk_over_many_pages_ends_done_and_never_edits_a_post_twice(pool: PgPool) {
    let user = make_user(&pool).await;
    let mut posts = vec![post(
        "pin",
        PostState::Published,
        true,
        "2021-01-01 12:00:00 GMT",
    )];
    for day in 1..=9 {
        posts.push(published(
            &format!("p{day}"),
            &format!("2020-01-{day:02} 12:00:00 GMT"),
        ));
    }
    posts.push(post(
        "draft",
        PostState::Other,
        false,
        "2020-01-05 13:00:00 GMT",
    ));
    let api = FakeTumblr::with_posts(posts, 3);
    let runner = PrivatizeRunner::new(api.clone(), pool.clone());
    let job = start_job(&pool, user, params(false)).await;

    let mut finished = false;
    for _ in 0..20 {
        if step(&pool, &runner, user, job.id).await == StepOutcome::Done {
            finished = true;
            break;
        }
    }

    assert!(finished, "the job should reach Done");
    assert_eq!(logged_ids(&pool, job.id).await.len(), 9);
    let mut calls = api.edit_calls();
    calls.sort();
    calls.dedup();
    assert_eq!(calls.len(), 9, "each post edited exactly once");
    assert_eq!(api.state_of("pin"), PostState::Published);
    assert_eq!(api.state_of("draft"), PostState::Other);
}

#[sqlx::test]
async fn budget_refusal_mid_page_does_not_refetch_the_page(pool: PgPool) {
    let user = make_user(&pool).await;
    let api = FakeTumblr::with_posts(
        vec![
            published("1", "2020-01-04 12:00:00 GMT"),
            published("2", "2020-01-03 12:00:00 GMT"),
            published("3", "2020-01-02 12:00:00 GMT"),
        ],
        50,
    );
    api.budget_runs_out_after(Some(1));
    let runner = PrivatizeRunner::new(api.clone(), pool.clone());
    let job = start_job(&pool, user, params(false)).await;

    let first = step(&pool, &runner, user, job.id).await;

    assert!(matches!(first, StepOutcome::WaitUntil(_)), "{first:?}");
    assert_eq!(api.posts_calls(), 1);
    assert_eq!(logged_ids(&pool, job.id).await, vec!["1"]);

    // Budget is back. The step carries on with the posts it already knows about; it does not
    // spend a call re-fetching a page it has already seen (which, with a tight budget,
    // would use up every call and never get to the edits).
    api.budget_runs_out_after(None);
    step(&pool, &runner, user, job.id).await;

    assert_eq!(
        api.posts_calls(),
        1,
        "the page was not fetched a second time"
    );
    assert_eq!(api.edit_calls(), vec!["1", "2", "3"]);
    assert_eq!(logged_ids(&pool, job.id).await, vec!["1", "2", "3"]);
}

#[sqlx::test]
async fn each_edit_is_logged_as_soon_as_it_happens(pool: PgPool) {
    let user = make_user(&pool).await;
    let api = FakeTumblr::with_posts(
        vec![
            published("1", "2020-01-04 12:00:00 GMT"),
            published("2", "2020-01-03 12:00:00 GMT"),
            published("3", "2020-01-02 12:00:00 GMT"),
        ],
        50,
    );
    // The process "dies" (here: the third edit fails hard) after two posts were made private.
    api.fail_edit_of("3");
    let runner = PrivatizeRunner::new(api.clone(), pool.clone());
    let job = start_job(&pool, user, params(false)).await;

    step(&pool, &runner, user, job.id).await;

    assert_eq!(logged_ids(&pool, job.id).await, vec!["1", "2"]);
    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.progress["changed"], 2);
    assert_eq!(after.progress["pending"], json!(["3"]));
}

#[sqlx::test]
async fn a_finished_job_records_why_it_stopped(pool: PgPool) {
    let user = make_user(&pool).await;
    let runner = PrivatizeRunner::new(FakeTumblr::with_posts(vec![], 50), pool.clone());
    let job = start_job(&pool, user, params(false)).await;

    step(&pool, &runner, user, job.id).await;

    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        after.progress["stopped"]
            .as_str()
            .is_some_and(|s| s.contains("no posts")),
        "{}",
        after.progress
    );
}

#[sqlx::test]
async fn running_the_job_again_after_a_cancel_reaches_older_public_posts(pool: PgPool) {
    let user = make_user(&pool).await;
    // The 8 newest posts are already private (done by an earlier, cancelled job); two older
    // public ones remain. With 2 posts per page that is 4 pages with nothing to change first.
    let mut posts = vec![];
    for day in 10..18 {
        posts.push(post(
            &format!("priv{day}"),
            PostState::Private,
            false,
            &format!("2020-02-{day:02} 12:00:00 GMT"),
        ));
    }
    posts.push(published("old1", "2020-01-02 12:00:00 GMT"));
    posts.push(published("old2", "2020-01-01 12:00:00 GMT"));
    let api = FakeTumblr::with_posts(posts, 2);
    let runner = PrivatizeRunner::new(api.clone(), pool.clone());
    let job = start_job(&pool, user, params(false)).await;

    for _ in 0..20 {
        if step(&pool, &runner, user, job.id).await == StepOutcome::Done {
            break;
        }
    }

    assert_eq!(api.edit_calls(), vec!["old1", "old2"]);
}

// ---- the real HTTP client, against a mock Tumblr ----

async fn page_mock(tumblr: &MockServer, before: Option<i64>, posts: serde_json::Value) {
    let mut builder = Mock::given(method("GET")).and(path("/v2/blog/b.tumblr.com/posts"));
    if let Some(before) = before {
        builder = builder.and(query_param("before", before.to_string()));
    }
    let mut mock = builder.respond_with(
        ResponseTemplate::new(200).set_body_json(json!({"response": {"posts": posts}})),
    );
    if before.is_some() {
        // Lower number = tried first, so these win over the "first page" mock below.
        mock = mock.with_priority(1);
    }
    mock.mount(tumblr).await;
}

fn api_post(id: &str, date: &str, pinned: bool) -> serde_json::Value {
    json!({"id_string": id, "post_url": format!("https://b.tumblr.com/post/{id}"), "reblog_key": "rk",
           "state": "published", "is_pinned": pinned, "date": date})
}

#[sqlx::test]
async fn full_flow_with_wiremock_privatizes_three_pages_then_done(pool: PgPool) {
    let tumblr = MockServer::start().await;
    let pin = |_n: i32| api_post("pin", "2021-01-01 12:00:00 GMT", true);
    page_mock(
        &tumblr,
        None,
        json!([
            pin(1),
            api_post("a1", "2020-03-03 12:00:00 GMT", false),
            api_post("a2", "2020-03-02 12:00:00 GMT", false)
        ]),
    )
    .await;
    page_mock(
        &tumblr,
        Some(unix("2020-03-02 12:00:00 GMT")),
        json!([
            pin(2),
            api_post("b1", "2020-02-03 12:00:00 GMT", false),
            api_post("b2", "2020-02-02 12:00:00 GMT", false)
        ]),
    )
    .await;
    page_mock(
        &tumblr,
        Some(unix("2020-02-02 12:00:00 GMT")),
        json!([
            pin(3),
            api_post("c1", "2020-01-03 12:00:00 GMT", false),
            api_post("c2", "2020-01-02 12:00:00 GMT", false)
        ]),
    )
    .await;
    // After the third page there is nothing left but the pinned post.
    page_mock(
        &tumblr,
        Some(unix("2020-01-02 12:00:00 GMT")),
        json!([pin(4)]),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/v2/blog/b.tumblr.com/post/edit"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response": {"id": "x"}})))
        .mount(&tumblr)
        .await;

    let user = make_user(&pool).await;
    let tokens = TokenSet {
        access_token: "access".to_string().into(),
        refresh_token: Some("refresh".to_string().into()),
        expires_in_secs: 3600,
    };
    connections::save(&pool, &TEST_TOKEN_KEY, user, &tokens)
        .await
        .unwrap();
    let config = test_config_with(&[("TUMBLR_API_BASE", &tumblr.uri())]);
    let api = HttpTumblr::new(reqwest::Client::new(), Arc::new(config), pool.clone());
    let runner = PrivatizeRunner::new(api, pool.clone());
    let job = start_job(&pool, user, params(false)).await;

    for _ in 0..10 {
        if !step_once(&pool, &runner, &RunnerConfig::default())
            .await
            .unwrap()
        {
            break;
        }
    }

    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after.status,
        JobStatus::Done,
        "last error: {:?}",
        after.last_error
    );
    assert_eq!(changed_items::count(&pool, job.id).await.unwrap(), 6);
    let edits = tumblr
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with("/post/edit"))
        .count();
    assert_eq!(edits, 6);
}

// ---- the estimate ----

#[test]
fn a_small_blog_is_under_an_hour() {
    use tumblr_site::jobs::limiter::Limits;
    use tumblr_site::jobs::privatize::estimate;
    let estimate = estimate(100, &Limits::default(), 0);
    assert_eq!(estimate.calls, 102); // 2 pages + 100 edits, worst case
    assert_eq!(estimate.describe(), "under an hour");
}

#[test]
fn a_big_blog_is_limited_by_the_per_user_daily_allowance() {
    use tumblr_site::jobs::limiter::Limits;
    use tumblr_site::jobs::privatize::estimate;
    // 10,000 posts = 10,200 calls; 1,500 a day means about 7 days (the first partly today).
    let text = estimate(10_000, &Limits::default(), 0).describe();
    assert!(text.contains("days"), "{text}");
    let unused = estimate(10_000, &Limits::default(), 0);
    let mostly_used = estimate(10_000, &Limits::default(), 1_400);
    assert!(
        mostly_used.hours >= unused.hours,
        "less free budget today can only take longer"
    );
}

#[test]
fn a_medium_blog_is_measured_in_hours() {
    use tumblr_site::jobs::limiter::Limits;
    use tumblr_site::jobs::privatize::estimate;
    let limits = Limits {
        hourly: 900,
        daily: 4500,
        per_user_daily: 100_000,
    };
    // 2,000 posts = 2,040 calls at 900/hour is about 2.3 hours.
    assert_eq!(estimate(2_000, &limits, 0).describe(), "about 2 hours");
}
