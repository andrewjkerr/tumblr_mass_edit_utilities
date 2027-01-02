mod common;

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;
use sqlx::PgPool;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use tumblr_site::db::jobs::{self, Job, JobKind, JobStatus};
use tumblr_site::db::users;
use tumblr_site::jobs::queue::{self, EnqueueResult};
use tumblr_site::jobs::runner::{
    JobKindRunner, MAX_ATTEMPTS, RunnerConfig, StepOutcome, run_forever, step_once,
};
use uuid::Uuid;

async fn make_user(pool: &PgPool, name: &str) -> Uuid {
    users::upsert_with_blogs(pool, name, &[]).await.unwrap().id
}

async fn enqueue_for(pool: &PgPool, user: Uuid) -> Job {
    match queue::enqueue(pool, user, JobKind::PrivatizePosts, json!({"blog": "b"}))
        .await
        .unwrap()
    {
        EnqueueResult::Created(job) => job,
        EnqueueResult::AlreadyActive(_) => panic!("user already had an active job"),
    }
}

async fn status_of(pool: &PgPool, user: Uuid, job: Uuid) -> JobStatus {
    jobs::find_for_user(pool, user, job)
        .await
        .unwrap()
        .unwrap()
        .status
}

fn quick_config() -> RunnerConfig {
    RunnerConfig {
        poll_interval: Duration::from_millis(20),
        heartbeat_every: Duration::from_millis(20),
        stale_after: Duration::from_secs(90),
    }
}

/// A fake job runner: hands back scripted outcomes, one per step, and remembers what it saw.
struct ScriptedRunner {
    outcomes: Mutex<VecDeque<anyhow::Result<StepOutcome>>>,
    seen_cursors: Mutex<Vec<Option<serde_json::Value>>>,
    pool: PgPool,
}

impl ScriptedRunner {
    fn new(pool: &PgPool, outcomes: Vec<anyhow::Result<StepOutcome>>) -> Self {
        ScriptedRunner {
            outcomes: Mutex::new(outcomes.into()),
            seen_cursors: Mutex::new(vec![]),
            pool: pool.clone(),
        }
    }
}

impl JobKindRunner for ScriptedRunner {
    async fn run_step(&self, job: &Job) -> anyhow::Result<StepOutcome> {
        self.seen_cursors.lock().unwrap().push(job.cursor.clone());
        // Like a real step, save progress: the cursor counts the steps taken so far.
        let steps_before = job
            .cursor
            .as_ref()
            .and_then(|c| c["n"].as_i64())
            .unwrap_or(0);
        let mut conn = self.pool.acquire().await?;
        queue::save_step(
            &mut conn,
            job.id,
            &json!({"n": steps_before + 1}),
            &json!({"steps": steps_before + 1}),
        )
        .await?;
        self.outcomes
            .lock()
            .unwrap()
            .pop_front()
            .expect("script ran out of outcomes")
    }
}

#[sqlx::test]
async fn claim_next_returns_none_when_empty(pool: PgPool) {
    assert!(queue::claim_next(&pool).await.unwrap().is_none());
}

#[sqlx::test]
async fn claim_marks_the_job_running_with_a_heartbeat(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let job = enqueue_for(&pool, user).await;

    let claimed = queue::claim_next(&pool).await.unwrap().unwrap();

    assert_eq!(claimed.id, job.id);
    assert_eq!(claimed.status, JobStatus::Running);
    assert!(claimed.heartbeat_at.is_some());
    assert!(claimed.last_run_at.is_some());
}

#[sqlx::test]
async fn two_workers_never_claim_the_same_job(pool: PgPool) {
    let mut expected = HashSet::new();
    for i in 0..6 {
        let user = make_user(&pool, &format!("user{i}")).await;
        expected.insert(enqueue_for(&pool, user).await.id);
    }

    // Six "workers" all reach for a job at the same moment.
    let claims: Vec<_> = (0..6)
        .map(|_| {
            let pool = pool.clone();
            tokio::spawn(async move { queue::claim_next(&pool).await.unwrap() })
        })
        .collect();
    let mut claimed = HashSet::new();
    for claim in claims {
        let job = claim.await.unwrap().expect("each worker should get a job");
        assert!(claimed.insert(job.id), "job {} was claimed twice", job.id);
    }

    assert_eq!(claimed, expected);
    assert!(queue::claim_next(&pool).await.unwrap().is_none());
}

#[sqlx::test]
async fn claim_skips_jobs_with_future_run_after(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let job = enqueue_for(&pool, user).await;
    sqlx::query("UPDATE jobs SET run_after = now() + interval '1 hour' WHERE id = $1")
        .bind(job.id)
        .execute(&pool)
        .await
        .unwrap();

    assert!(queue::claim_next(&pool).await.unwrap().is_none());
}

#[sqlx::test]
async fn claim_prefers_user_who_ran_least_recently(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let bob = make_user(&pool, "bob").await;
    let alice_job = enqueue_for(&pool, alice).await;
    let bob_job = enqueue_for(&pool, bob).await;
    // Alice ran a minute ago, Bob ten minutes ago: Bob has waited longer.
    sqlx::query("UPDATE jobs SET last_run_at = now() - interval '1 minute' WHERE id = $1")
        .bind(alice_job.id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET last_run_at = now() - interval '10 minutes' WHERE id = $1")
        .bind(bob_job.id)
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(
        queue::claim_next(&pool).await.unwrap().unwrap().id,
        bob_job.id
    );
}

#[sqlx::test]
async fn a_job_that_never_ran_goes_before_one_that_did(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let bob = make_user(&pool, "bob").await;
    let alice_job = enqueue_for(&pool, alice).await;
    let bob_job = enqueue_for(&pool, bob).await;
    sqlx::query("UPDATE jobs SET last_run_at = now() - interval '1 hour' WHERE id = $1")
        .bind(alice_job.id)
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(
        queue::claim_next(&pool).await.unwrap().unwrap().id,
        bob_job.id
    );
}

#[sqlx::test]
async fn second_enqueue_for_same_user_returns_already_active(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let first = enqueue_for(&pool, user).await;

    let second = queue::enqueue(&pool, user, JobKind::PrivatizePosts, json!({}))
        .await
        .unwrap();

    match second {
        EnqueueResult::AlreadyActive(existing) => assert_eq!(existing.id, first.id),
        EnqueueResult::Created(_) => panic!("a second active job was created"),
    }
}

#[sqlx::test]
async fn simultaneous_enqueues_create_exactly_one_job(pool: PgPool) {
    let user = make_user(&pool, "alice").await;

    let attempts: Vec<_> = (0..8)
        .map(|_| {
            let pool = pool.clone();
            tokio::spawn(async move {
                queue::enqueue(&pool, user, JobKind::PrivatizePosts, json!({}))
                    .await
                    .unwrap()
            })
        })
        .collect();
    let mut created = 0;
    for attempt in attempts {
        if matches!(attempt.await.unwrap(), EnqueueResult::Created(_)) {
            created += 1;
        }
    }

    assert_eq!(created, 1);
}

#[sqlx::test]
async fn a_finished_job_does_not_block_a_new_one(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let first = enqueue_for(&pool, user).await;
    queue::finish(&pool, first.id, JobStatus::Done, None)
        .await
        .unwrap();

    assert!(matches!(
        queue::enqueue(&pool, user, JobKind::PrivatizePosts, json!({}))
            .await
            .unwrap(),
        EnqueueResult::Created(_)
    ));
}

#[sqlx::test]
async fn requeue_stale_resets_running_job_with_old_heartbeat(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let bob = make_user(&pool, "bob").await;
    let dead = enqueue_for(&pool, alice).await;
    let alive = enqueue_for(&pool, bob).await;
    queue::claim_next(&pool).await.unwrap();
    queue::claim_next(&pool).await.unwrap();
    sqlx::query("UPDATE jobs SET heartbeat_at = now() - interval '10 minutes' WHERE id = $1")
        .bind(dead.id)
        .execute(&pool)
        .await
        .unwrap();

    let requeued = queue::requeue_stale(&pool, Duration::from_secs(90))
        .await
        .unwrap();

    assert_eq!(requeued, 1);
    assert_eq!(status_of(&pool, alice, dead.id).await, JobStatus::Queued);
    assert_eq!(status_of(&pool, bob, alive.id).await, JobStatus::Running);
}

#[sqlx::test]
async fn heartbeat_moves_the_timestamp_forward(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let job = enqueue_for(&pool, user).await;
    queue::claim_next(&pool).await.unwrap();
    sqlx::query("UPDATE jobs SET heartbeat_at = now() - interval '10 minutes' WHERE id = $1")
        .bind(job.id)
        .execute(&pool)
        .await
        .unwrap();

    queue::heartbeat(&pool, job.id).await.unwrap();

    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert!(after.heartbeat_at.unwrap() > OffsetDateTime::now_utc() - time::Duration::seconds(30));
}

#[sqlx::test]
async fn jobs_of_other_users_are_invisible(pool: PgPool) {
    let alice = make_user(&pool, "alice").await;
    let bob = make_user(&pool, "bob").await;
    let job = enqueue_for(&pool, alice).await;

    assert!(
        jobs::find_for_user(&pool, bob, job.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!queue::cancel(&pool, bob, job.id).await.unwrap());
    assert_eq!(status_of(&pool, alice, job.id).await, JobStatus::Queued);
}

// ---- the step runner ----

#[sqlx::test]
async fn step_once_returns_false_when_nothing_is_due(pool: PgPool) {
    let runner = ScriptedRunner::new(&pool, vec![]);
    assert!(!step_once(&pool, &runner, &quick_config()).await.unwrap());
}

#[sqlx::test]
async fn continue_requeues_the_job_and_resets_attempts(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let job = enqueue_for(&pool, user).await;
    let runner = ScriptedRunner::new(&pool, vec![Ok(StepOutcome::Continue)]);

    assert!(step_once(&pool, &runner, &quick_config()).await.unwrap());

    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.status, JobStatus::Queued);
    assert_eq!(after.attempts, 0);
}

#[sqlx::test]
async fn done_finishes_the_job(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let job = enqueue_for(&pool, user).await;
    let runner = ScriptedRunner::new(&pool, vec![Ok(StepOutcome::Done)]);

    step_once(&pool, &runner, &quick_config()).await.unwrap();

    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.status, JobStatus::Done);
    assert!(after.finished_at.is_some());
}

#[sqlx::test]
async fn wait_until_requeues_with_that_run_after(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let job = enqueue_for(&pool, user).await;
    let when = OffsetDateTime::now_utc() + time::Duration::hours(2);
    let runner = ScriptedRunner::new(&pool, vec![Ok(StepOutcome::WaitUntil(when))]);

    step_once(&pool, &runner, &quick_config()).await.unwrap();

    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.status, JobStatus::Queued);
    assert!((after.run_after - when).abs() < time::Duration::seconds(1));
    assert_eq!(after.attempts, 0, "waiting for budget is not a failure");
    // It is not claimable until then.
    assert!(queue::claim_next(&pool).await.unwrap().is_none());
}

#[sqlx::test]
async fn needs_reauth_outcome_sets_that_status(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let job = enqueue_for(&pool, user).await;
    let runner = ScriptedRunner::new(&pool, vec![Ok(StepOutcome::NeedsReauth)]);

    step_once(&pool, &runner, &quick_config()).await.unwrap();

    assert_eq!(status_of(&pool, user, job.id).await, JobStatus::NeedsReauth);
    // Still counts as the user's one active job.
    assert!(matches!(
        queue::enqueue(&pool, user, JobKind::PrivatizePosts, json!({}))
            .await
            .unwrap(),
        EnqueueResult::AlreadyActive(_)
    ));
}

#[sqlx::test]
async fn retry_backs_off_and_fails_after_five_attempts(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let job = enqueue_for(&pool, user).await;
    let outcomes = (0..MAX_ATTEMPTS)
        .map(|_| Ok(StepOutcome::Retry("boom".into())))
        .collect();
    let runner = ScriptedRunner::new(&pool, outcomes);

    for attempt in 1..MAX_ATTEMPTS {
        step_once(&pool, &runner, &quick_config()).await.unwrap();
        let after = jobs::find_for_user(&pool, user, job.id)
            .await
            .unwrap()
            .unwrap();
        // The first few failures are only retried, never "failed".
        assert_eq!(after.status, JobStatus::Queued, "attempt {attempt}");
        assert_eq!(after.attempts, attempt);
        assert_eq!(after.last_error.as_deref(), Some("boom"));
        assert!(
            after.run_after > OffsetDateTime::now_utc(),
            "backoff should delay the retry"
        );
        // Skip the wait so the test can run the next attempt now.
        sqlx::query("UPDATE jobs SET run_after = now() WHERE id = $1")
            .bind(job.id)
            .execute(&pool)
            .await
            .unwrap();
    }
    step_once(&pool, &runner, &quick_config()).await.unwrap();

    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.status, JobStatus::Failed);
    assert_eq!(after.last_error.as_deref(), Some("boom"));
}

#[sqlx::test]
async fn a_runner_error_is_treated_as_a_retry_not_a_failure(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let job = enqueue_for(&pool, user).await;
    let runner = ScriptedRunner::new(&pool, vec![Err(anyhow::anyhow!("kaboom"))]);

    step_once(&pool, &runner, &quick_config()).await.unwrap();

    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.status, JobStatus::Queued);
    assert_eq!(after.attempts, 1);
    // People see a plain sentence; the technical detail goes to the log.
    let message = after.last_error.unwrap();
    assert!(message.contains("went wrong on our side"), "{message}");
    assert!(!message.contains("kaboom"));
}

/// A runner that cancels its own job part-way through the step, like a user clicking "cancel"
/// while a step is running.
struct CancelsMidStep {
    pool: PgPool,
}

impl JobKindRunner for CancelsMidStep {
    async fn run_step(&self, job: &Job) -> anyhow::Result<StepOutcome> {
        queue::cancel(&self.pool, job.user_id, job.id).await?;
        Ok(StepOutcome::Continue)
    }
}

#[sqlx::test]
async fn cancel_flag_stops_job_between_steps(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let job = enqueue_for(&pool, user).await;

    step_once(
        &pool,
        &CancelsMidStep { pool: pool.clone() },
        &quick_config(),
    )
    .await
    .unwrap();

    // The step finished, but the job was not put back in the queue.
    assert_eq!(status_of(&pool, user, job.id).await, JobStatus::Cancelled);
    assert!(
        !step_once(
            &pool,
            &CancelsMidStep { pool: pool.clone() },
            &quick_config()
        )
        .await
        .unwrap()
    );
}

#[sqlx::test]
async fn cancelling_a_queued_job_cancels_it_immediately(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let job = enqueue_for(&pool, user).await;

    assert!(queue::cancel(&pool, user, job.id).await.unwrap());

    assert_eq!(status_of(&pool, user, job.id).await, JobStatus::Cancelled);
    assert!(queue::claim_next(&pool).await.unwrap().is_none());
    // Cancelling again has nothing to do.
    assert!(!queue::cancel(&pool, user, job.id).await.unwrap());
}

#[sqlx::test]
async fn worker_resumes_from_saved_cursor_after_restart(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let job = enqueue_for(&pool, user).await;

    // The first worker takes two steps...
    let first_worker = ScriptedRunner::new(
        &pool,
        vec![Ok(StepOutcome::Continue), Ok(StepOutcome::Continue)],
    );
    step_once(&pool, &first_worker, &quick_config())
        .await
        .unwrap();
    step_once(&pool, &first_worker, &quick_config())
        .await
        .unwrap();
    // ...and then dies in the middle of a third: claimed, running, no more heartbeats.
    let abandoned = queue::claim_next(&pool).await.unwrap().unwrap();
    assert_eq!(abandoned.cursor, Some(json!({"n": 2})));
    sqlx::query("UPDATE jobs SET heartbeat_at = now() - interval '10 minutes' WHERE id = $1")
        .bind(job.id)
        .execute(&pool)
        .await
        .unwrap();
    drop(first_worker);

    // A new worker starts up, notices the abandoned job, and carries on from step 3.
    assert_eq!(
        queue::requeue_stale(&pool, Duration::from_secs(90))
            .await
            .unwrap(),
        1
    );
    let second_worker = ScriptedRunner::new(&pool, vec![Ok(StepOutcome::Done)]);
    step_once(&pool, &second_worker, &quick_config())
        .await
        .unwrap();

    assert_eq!(
        *second_worker.seen_cursors.lock().unwrap(),
        vec![Some(json!({"n": 2}))]
    );
    let after = jobs::find_for_user(&pool, user, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.status, JobStatus::Done);
    assert_eq!(after.cursor, Some(json!({"n": 3})));
}

#[sqlx::test]
async fn run_forever_works_through_a_job_and_stops_on_shutdown(pool: PgPool) {
    let user = make_user(&pool, "alice").await;
    let job = enqueue_for(&pool, user).await;
    let runner = ScriptedRunner::new(
        &pool,
        vec![
            Ok(StepOutcome::Continue),
            Ok(StepOutcome::Continue),
            Ok(StepOutcome::Done),
        ],
    );
    let shutdown = CancellationToken::new();
    let worker = tokio::spawn(run_forever(
        pool.clone(),
        runner,
        quick_config(),
        shutdown.clone(),
    ));

    // Wait (up to 5 s) for the job to finish.
    for _ in 0..250 {
        if status_of(&pool, user, job.id).await == JobStatus::Done {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(status_of(&pool, user, job.id).await, JobStatus::Done);

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .expect("worker should stop promptly after shutdown")
        .unwrap();
}

#[test]
fn backoff_doubles_each_attempt_and_is_capped() {
    use tumblr_site::jobs::runner::backoff;
    assert_eq!(backoff(1, 0.0), Duration::from_secs(10));
    assert_eq!(backoff(2, 0.0), Duration::from_secs(20));
    assert_eq!(backoff(3, 0.0), Duration::from_secs(40));
    assert_eq!(backoff(20, 0.0), Duration::from_secs(15 * 60));
}

#[test]
fn backoff_adds_up_to_twenty_percent_jitter() {
    use tumblr_site::jobs::runner::backoff;
    assert_eq!(backoff(1, 0.5), Duration::from_secs(11));
    assert!(backoff(1, 0.999) < Duration::from_secs(12));
    assert!(backoff(1, 0.999) > Duration::from_secs(11));
}
