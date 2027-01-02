mod common;

use std::sync::Mutex;
use std::time::Duration;

use common::*;
use serde_json::json;
use sqlx::PgPool;
use time::OffsetDateTime;
use tumblr_site::db::jobs::{self, Job, JobKind, JobStatus};
use tumblr_site::db::{api_calls, connections, users};
use tumblr_site::jobs::limiter::{
    Budget, BudgetKeeper, Limits, RecordOnlyBudget, WaitReason, WorkerBudget,
};
use tumblr_site::jobs::queue::{self, EnqueueResult};
use tumblr_site::jobs::runner::{JobKindRunner, RunnerConfig, StepOutcome, step_once};
use tumblr_site::tumblr::client::{HttpTumblr, TumblrApi};
use tumblr_site::tumblr::error::TumblrError;
use tumblr_site::tumblr::types::TokenSet;
use uuid::Uuid;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn limits(hourly: u32, daily: u32, per_user_daily: u32) -> Limits {
    Limits {
        hourly,
        daily,
        per_user_daily,
    }
}

async fn make_user(pool: &PgPool, name: &str) -> Uuid {
    users::upsert_with_blogs(pool, name, &[]).await.unwrap().id
}

#[sqlx::test]
async fn hourly_cap_is_a_rolling_hour_and_retry_at_is_when_the_oldest_call_ages_out(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let budget = WorkerBudget::new(pool.clone(), limits(3, 1000, 1000));
    // Three calls made 40 minutes ago fill the hour.
    for _ in 0..3 {
        sqlx::query(
            "INSERT INTO api_calls (user_id, at) VALUES ($1, now() - interval '40 minutes')",
        )
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    }

    let wait = budget.acquire(Some(user)).await.unwrap_err();

    assert_eq!(wait.reason, WaitReason::Hourly);
    // They leave the window in 20 minutes: not before, and not "a few seconds from now".
    let until = wait.retry_at - OffsetDateTime::now_utc();
    assert!(
        until > time::Duration::minutes(19) && until < time::Duration::minutes(21),
        "{until}"
    );
}

#[sqlx::test]
async fn the_hourly_limit_holds_across_a_worker_restart(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let first = WorkerBudget::new(pool.clone(), limits(3, 1000, 1000));
    for _ in 0..3 {
        first.acquire(Some(user)).await.unwrap();
    }

    // A fresh process (restart, crash loop) does not get a fresh allowance.
    let second = WorkerBudget::new(pool.clone(), limits(3, 1000, 1000));

    assert_eq!(
        second.acquire(Some(user)).await.unwrap_err().reason,
        WaitReason::Hourly
    );
}

#[sqlx::test]
async fn web_calls_count_toward_the_hourly_limit_too(pool: PgPool) {
    let web = RecordOnlyBudget::new(pool.clone());
    for _ in 0..3 {
        web.acquire(None).await.unwrap();
    }

    let worker = WorkerBudget::new(pool.clone(), limits(3, 1000, 1000));

    assert_eq!(
        worker.acquire(None).await.unwrap_err().reason,
        WaitReason::Hourly
    );
}

#[sqlx::test]
async fn calls_older_than_an_hour_do_not_count_toward_the_hourly_limit(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    sqlx::query("INSERT INTO api_calls (user_id, at) VALUES ($1, now() - interval '61 minutes')")
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    let budget = WorkerBudget::new(pool.clone(), limits(1, 1000, 1000));

    budget
        .acquire(Some(user))
        .await
        .expect("the old call is outside the hour");
}

#[sqlx::test]
async fn daily_cap_counts_a_rolling_24_hours_not_a_calendar_day(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    // Two calls 23 hours ago (still in the window) and one 25 hours ago (outside it).
    for hours in [23, 23, 25] {
        sqlx::query(
            "INSERT INTO api_calls (user_id, at) VALUES ($1, now() - make_interval(hours => $2))",
        )
        .bind(user)
        .bind(hours)
        .execute(&pool)
        .await
        .unwrap();
    }
    let budget = WorkerBudget::new(pool.clone(), limits(1000, 2, 1000));

    let wait = budget.acquire(Some(user)).await.unwrap_err();

    assert_eq!(wait.reason, WaitReason::Daily);
    // The oldest counted call is 23h old, so a slot frees up in about an hour.
    let until = wait.retry_at - OffsetDateTime::now_utc();
    assert!(
        until > time::Duration::minutes(55) && until < time::Duration::minutes(65),
        "{until}"
    );
}

#[sqlx::test]
async fn per_user_allowance_blocks_only_that_user(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let bob = make_user(&pool, "bob").await;
    let budget = WorkerBudget::new(pool.clone(), limits(1000, 1000, 2));
    budget.acquire(Some(alice)).await.unwrap();
    budget.acquire(Some(alice)).await.unwrap();

    let wait = budget.acquire(Some(alice)).await.unwrap_err();

    assert_eq!(wait.reason, WaitReason::UserAllowance);
    budget
        .acquire(Some(bob))
        .await
        .expect("bob has his own allowance");
}

#[sqlx::test]
async fn web_calls_count_toward_the_daily_total(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let web = RecordOnlyBudget::new(pool.clone());
    web.acquire(Some(user)).await.unwrap();
    web.acquire(None).await.unwrap(); // e.g. a login call, before we know who

    let worker = WorkerBudget::new(pool.clone(), limits(1000, 2, 1000));
    let wait = worker.acquire(Some(user)).await.unwrap_err();

    assert_eq!(wait.reason, WaitReason::Daily);
}

#[sqlx::test]
async fn the_web_budget_never_blocks(pool: PgPool) {
    let web = RecordOnlyBudget::new(pool.clone());
    for _ in 0..50 {
        web.acquire(None).await.unwrap();
    }
    assert_eq!(api_calls::count_last_day(&pool, None).await.unwrap(), 50);
}

#[sqlx::test]
async fn a_refused_call_is_not_counted(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let budget = WorkerBudget::new(pool.clone(), limits(1000, 1000, 1));
    budget.acquire(Some(user)).await.unwrap();
    for _ in 0..5 {
        assert!(budget.acquire(Some(user)).await.is_err());
    }
    assert_eq!(
        api_calls::count_last_day(&pool, Some(user)).await.unwrap(),
        1
    );
}

#[sqlx::test]
async fn after_a_tumblr_429_everything_waits_about_an_hour(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let budget = WorkerBudget::new(pool.clone(), Limits::default());

    budget.note_rate_limited();
    let wait = budget.acquire(Some(user)).await.unwrap_err();

    assert_eq!(wait.reason, WaitReason::TumblrRateLimited);
    let until = wait.retry_at - OffsetDateTime::now_utc();
    assert!(
        until > time::Duration::minutes(55) && until <= time::Duration::minutes(60),
        "{until}"
    );
}

// ---- fairness: the queue plus the shared budget ----

struct RecordsWhoRan {
    order: Mutex<Vec<Uuid>>,
}

impl JobKindRunner for RecordsWhoRan {
    async fn run_step(&self, job: &Job) -> anyhow::Result<StepOutcome> {
        self.order.lock().unwrap().push(job.user_id);
        Ok(StepOutcome::Continue)
    }
}

#[sqlx::test]
async fn two_users_jobs_interleave_when_budget_is_shared(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let bob = make_user(&pool, "bob").await;
    for user in [alice, bob] {
        queue::enqueue(&pool, user, JobKind::PrivatizePosts, json!({}))
            .await
            .unwrap();
    }
    let runner = RecordsWhoRan {
        order: Mutex::new(vec![]),
    };
    let config = RunnerConfig::default();

    for _ in 0..6 {
        assert!(step_once(&pool, &runner, &config).await.unwrap());
    }

    let order = runner.order.lock().unwrap().clone();
    // Never the same user twice in a row, and each gets half of the steps.
    assert!(order.windows(2).all(|pair| pair[0] != pair[1]), "{order:?}");
    assert_eq!(order.iter().filter(|u| **u == alice).count(), 3);
    assert_eq!(order.iter().filter(|u| **u == bob).count(), 3);
}

// ---- turning "out of budget" into "try again later" ----

#[test]
fn budget_exhausted_maps_to_wait_until_that_time() {
    let retry_at = OffsetDateTime::now_utc() + time::Duration::hours(3);
    let error = TumblrError::BudgetExhausted {
        retry_at,
        reason: "daily".into(),
    };
    assert_eq!(StepOutcome::from(&error), StepOutcome::WaitUntil(retry_at));
}

#[test]
fn tumblr_429_maps_to_waiting_about_an_hour() {
    let StepOutcome::WaitUntil(when) = StepOutcome::from(&TumblrError::RateLimited) else {
        panic!("expected WaitUntil")
    };
    let until = when - OffsetDateTime::now_utc();
    assert!(
        until > time::Duration::minutes(55) && until <= time::Duration::minutes(61),
        "{until}"
    );
}

#[test]
fn a_tumblr_error_page_is_never_shown_to_the_user_as_raw_text() {
    let html_error = TumblrError::Api {
        status: 502,
        message: "<html><body>Bad Gateway nginx/1.2</body></html>".into(),
    };

    let StepOutcome::Retry(message) = StepOutcome::from(&html_error) else {
        panic!("a 502 should be retried");
    };

    assert_eq!(message, "Tumblr had a problem on its side (error 502).");
}

#[test]
fn unauthorized_maps_to_needs_reauth_and_other_errors_to_retry() {
    assert_eq!(
        StepOutcome::from(&TumblrError::Unauthorized),
        StepOutcome::NeedsReauth
    );
    let api = TumblrError::Api {
        status: 502,
        message: "Bad Gateway".into(),
    };
    assert!(matches!(StepOutcome::from(&api), StepOutcome::Retry(msg) if msg.contains("502")));
    assert!(matches!(
        StepOutcome::from(&TumblrError::Decode("x".into())),
        StepOutcome::Retry(_)
    ));
}

struct OutOfBudget;

impl JobKindRunner for OutOfBudget {
    async fn run_step(&self, _job: &Job) -> anyhow::Result<StepOutcome> {
        let error = TumblrError::BudgetExhausted {
            retry_at: OffsetDateTime::now_utc() + time::Duration::hours(5),
            reason: "daily".into(),
        };
        Ok(StepOutcome::from(&error))
    }
}

#[sqlx::test]
async fn budget_wait_requeues_job_with_run_after_instead_of_running(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let EnqueueResult::Created(job) =
        queue::enqueue(&pool, user, JobKind::PrivatizePosts, json!({}))
            .await
            .unwrap()
    else {
        panic!()
    };

    step_once(&pool, &OutOfBudget, &RunnerConfig::default())
        .await
        .unwrap();

    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    // Not "running" and not "failed": quietly waiting in the queue.
    assert_eq!(after.status, JobStatus::Queued);
    assert!(after.run_after > OffsetDateTime::now_utc() + time::Duration::hours(4));
    assert_eq!(after.attempts, 0);
    assert!(queue::claim_next(&pool).await.unwrap().is_none());
}

// ---- the real HTTP client goes through the budget ----

async fn tumblr_client(
    pool: &PgPool,
    tumblr: &MockServer,
    budget: BudgetKeeper,
) -> (HttpTumblr, Uuid) {
    let user = make_user(pool, "alice").await;
    let tokens = TokenSet {
        access_token: "old-access".to_string().into(),
        refresh_token: Some("old-refresh".to_string().into()),
        expires_in_secs: 3600,
    };
    connections::save(pool, &TEST_TOKEN_KEY, user, &tokens)
        .await
        .unwrap();
    let config = test_config_with(&[("TUMBLR_API_BASE", &tumblr.uri())]);
    let client = HttpTumblr::new(
        reqwest::Client::new(),
        std::sync::Arc::new(config),
        pool.clone(),
    )
    .with_budget(budget);
    (client, user)
}

fn user_info_ok() -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_json(json!({"response": {"user": {"name": "alice", "blogs": []}}}))
}

#[sqlx::test]
async fn http_client_counts_every_request_including_the_refresh_and_the_retry(pool: PgPool) {
    let tumblr = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/user/info"))
        .and(header("authorization", "Bearer old-access"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&tumblr)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/user/info"))
        .and(header("authorization", "Bearer new-access"))
        .respond_with(user_info_ok())
        .mount(&tumblr)
        .await;
    Mock::given(method("POST"))
        .and(path("/v2/oauth2/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"access_token": "new-access", "refresh_token": "r2", "expires_in": 2520}),
        ))
        .mount(&tumblr)
        .await;
    let (client, user) = tumblr_client(
        &pool,
        &tumblr,
        BudgetKeeper::RecordOnly(RecordOnlyBudget::new(pool.clone())),
    )
    .await;

    client.user_info(user).await.unwrap();

    // first attempt (401) + token refresh + second attempt = 3 calls to Tumblr = 3 counted.
    assert_eq!(
        api_calls::count_last_day(&pool, Some(user)).await.unwrap(),
        3
    );
    assert_eq!(tumblr.received_requests().await.unwrap().len(), 3);
}

#[sqlx::test]
async fn http_client_does_not_call_tumblr_when_out_of_budget(pool: PgPool) {
    let tumblr = MockServer::start().await; // no mocks: any request would be a failure
    let budget = BudgetKeeper::Worker(std::sync::Arc::new(WorkerBudget::new(
        pool.clone(),
        limits(1000, 1000, 0),
    )));
    let (client, user) = tumblr_client(&pool, &tumblr, budget).await;

    let result = client.user_info(user).await;

    assert!(
        matches!(result, Err(TumblrError::BudgetExhausted { .. })),
        "{result:?}"
    );
    assert!(tumblr.received_requests().await.unwrap().is_empty());
}

#[sqlx::test]
async fn http_client_tells_the_budget_about_a_429(pool: PgPool) {
    let tumblr = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/user/info"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&tumblr)
        .await;
    let worker = std::sync::Arc::new(WorkerBudget::new(pool.clone(), Limits::default()));
    let (client, user) = tumblr_client(&pool, &tumblr, BudgetKeeper::Worker(worker.clone())).await;

    assert!(matches!(
        client.user_info(user).await,
        Err(TumblrError::RateLimited)
    ));

    // Now the whole worker is paused: the next call is refused before reaching Tumblr.
    let before = tumblr.received_requests().await.unwrap().len();
    assert!(matches!(
        client.user_info(user).await,
        Err(TumblrError::BudgetExhausted { .. })
    ));
    assert_eq!(tumblr.received_requests().await.unwrap().len(), before);
}

#[sqlx::test]
async fn login_calls_are_counted_without_a_user(pool: PgPool) {
    // (the login route's own test lives in tests/login.rs; this checks the log accepts NULL users)
    api_calls::record(&pool, None).await.unwrap();
    assert_eq!(api_calls::count_last_day(&pool, None).await.unwrap(), 1);
    let _ = Duration::from_secs(0);
}
